//! Huffman codes and the bits of the coefficients.

use std::sync::OnceLock;

use crate::error::Error;

const LOOKUP_BITS: u32 = 12;

/// How far a coefficient is from the one before it when it ends the block instead.
pub(crate) const END_OF_BLOCK: usize = 128;
/// Flag of the lookup entries that need more work.
const PARTIAL: i32 = 1 << 7;

/// A Huffman code, as the file gives it. What decoding needs is made when a scan uses it: a small
/// file may define thousands of them.
#[derive(Clone)]
pub(crate) struct Code {
    counts: [u8; 16],
    symbols: Vec<u8>,
    table: OnceLock<Box<Huffman>>,
}

impl Code {
    /// `counts` are the numbers of symbols by length of code.
    pub(crate) fn new(counts: &[u8; 16], symbols: &[u8]) -> Result<Self, Error> {
        // More symbols than bytes, or than codes of a length.
        let mut free = 1i32;
        for &count in counts {
            free = 2 * free - i32::from(count);
            if free < 0 {
                return Err(Error::Corrupt("Huffman table"));
            }
        }
        if symbols.len() > 256 {
            return Err(Error::Corrupt("Huffman table"));
        }
        Ok(Self {
            counts: *counts,
            symbols: symbols.to_vec(),
            table: OnceLock::new(),
        })
    }

    pub(crate) fn table(&self) -> &Huffman {
        self.table
            .get_or_init(|| Box::new(Huffman::new(&self.counts, &self.symbols)))
    }
}

/// The tables of a code. For the next `LOOKUP_BITS` bits, `lookup` holds a whole coefficient if they
/// are enough: the bits to consume in bits 0..6, the distance from the coefficient before it in bits
/// 8..16 and its value in bits 16..32. With `PARTIAL`, bits 8..16 are only the symbol, and there are
/// no bits to consume if the code is longer.
#[derive(Clone)]
pub(crate) struct Huffman {
    lookup: [i32; 1 << LOOKUP_BITS],
    /// First code of each length above the last one, shifted to 16 bits.
    limits: [u32; 18],
    /// Index in `symbols` of the first code of each length, less that code.
    offsets: [i32; 17],
    symbols: [u8; 256],
    prefixes: OnceLock<Vec<u16>>,
}

/// The distance that a symbol gives to its coefficient.
#[inline(always)]
fn distance(symbol: u8) -> usize {
    match (symbol >> 4, symbol & 15) {
        // Sixteen zeros.
        (15, 0) => 16,
        (_, 0) => END_OF_BLOCK,
        (run, _) => usize::from(run) + 1,
    }
}

impl Huffman {
    fn new(counts: &[u8; 16], values: &[u8]) -> Self {
        let mut table = Self {
            lookup: [PARTIAL; 1 << LOOKUP_BITS],
            limits: [0; 18],
            offsets: [0; 17],
            symbols: [0; 256],
            prefixes: OnceLock::new(),
        };
        table.symbols[..values.len()].copy_from_slice(values);
        let (mut code, mut index) = (0u32, 0u32);
        for (length, &count) in (1u32..).zip(counts) {
            table.offsets[length as usize] = index as i32 - code as i32;
            for _ in 0..count {
                if length <= LOOKUP_BITS {
                    let free = LOOKUP_BITS - length;
                    let symbol = values[index as usize];
                    let size = u32::from(symbol & 15);
                    for rest in 0..1u32 << free {
                        let entry = if size <= free {
                            let value = extend(rest >> (free - size), size);
                            value << 16 | (distance(symbol) as i32) << 8 | (length + size) as i32
                        } else {
                            i32::from(symbol) << 8 | PARTIAL | length as i32
                        };
                        table.lookup[(code << free | rest) as usize] = entry;
                    }
                }
                code += 1;
                index += 1;
            }
            table.limits[length as usize] = code << (16 - length);
            code <<= 1;
        }
        table.limits[17] = u32::MAX;
        table
    }

    /// For the next `LOOKUP_BITS` bits, the symbol of the code they start with in bits 8..16 and
    /// its length, or 0 if it is longer. Progressive scans have a use of their own for the bits
    /// after the symbol, which `lookup` has already read.
    pub(crate) fn prefixes(&self) -> &[u16] {
        self.prefixes.get_or_init(|| self.make_prefixes())
    }

    fn make_prefixes(&self) -> Vec<u16> {
        let entry = |prefix: u32| {
            let next = prefix << (16 - LOOKUP_BITS);
            let length = (1..=LOOKUP_BITS).find(|&length| next < self.limits[length as usize])?;
            let index = (next >> (16 - length)) as i32 + self.offsets[length as usize];
            let symbol = *self.symbols.get(usize::try_from(index).ok()?)?;
            Some(u16::from(symbol) << 8 | length as u16)
        };
        let entries = 0..1 << LOOKUP_BITS;
        entries.map(|prefix| entry(prefix).unwrap_or(0)).collect()
    }
}

/// The signed value of the `size` bits of a coefficient.
#[inline(always)]
pub(crate) fn extend(bits: u32, size: u32) -> i32 {
    let value = bits as i32;
    // Half of the range, or 0 for a size of 0.
    if value < 1 << size >> 1 {
        value - (1 << size) + 1
    } else {
        value
    }
}

/// MSB-first bits of the coefficients, up to the next marker. After that it gives zeros, and
/// counts them.
#[derive(Clone, Copy)]
pub(crate) struct Bits<'a> {
    /// The data without the zero stuffed after each 0xFF.
    data: &'a [u8],
    position: usize,
    /// The next bits, from the highest one down.
    buffer: u64,
    count: u32,
    /// Bytes made up after the end of the data.
    pub(crate) missing: usize,
}

impl<'a> Bits<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            position: 0,
            buffer: 0,
            count: 0,
            missing: 0,
        }
    }

    /// The same state on other data, or on the same ones.
    pub(crate) fn with(self, data: &[u8]) -> Bits<'_> {
        Bits { data, ..self }
    }

    /// Whether more bits were consumed than the data has.
    pub(crate) fn overrun(&self) -> bool {
        self.missing * 8 > self.count as usize
    }

    /// Makes at least 56 bits available.
    #[inline(always)]
    pub(crate) fn refill(&mut self) {
        if let Some(bytes) = self
            .data
            .get(self.position..)
            .and_then(|rest| rest.first_chunk::<8>())
        {
            self.buffer |= u64::from_be_bytes(*bytes) >> (self.count & 63);
            self.position += ((63 - self.count) >> 3) as usize;
            self.count |= 56;
        } else {
            // By value: the state can then stay in registers.
            *self = self.refilled_at_end();
        }
    }

    #[cold]
    fn refilled_at_end(mut self) -> Self {
        while self.count < 56 {
            match self.data.get(self.position) {
                Some(&byte) => {
                    self.buffer |= u64::from(byte) << (56 - self.count);
                    self.position += 1;
                }
                None => self.missing += 1,
            }
            self.count += 8;
        }
        self
    }

    #[inline(always)]
    fn skip(&mut self, bits: u32) {
        self.buffer <<= bits;
        self.count -= bits;
    }

    /// Reads a coefficient: its distance from the one before it, and its value. That takes 27 bits
    /// at most.
    #[inline(always)]
    pub(crate) fn coefficient(&mut self, table: &Huffman) -> Result<(usize, i32), Error> {
        let entry = table.lookup[(self.buffer >> (64 - LOOKUP_BITS)) as usize];
        self.skip(entry as u32 & 63);
        if entry & PARTIAL == 0 {
            return Ok(((entry >> 8) as usize & 255, entry >> 16));
        }
        let symbol = if entry & 63 == 0 {
            self.long_symbol(table)?
        } else {
            (entry >> 8) as u8
        };
        let size = u32::from(symbol & 15);
        // The most that 8-bit samples need.
        if size > 11 {
            return Err(Error::Corrupt("coefficients"));
        }
        // In two steps, for a size of 0.
        let value = (self.buffer >> 1 >> (63 - size)) as u32;
        self.skip(size);
        Ok((distance(symbol), extend(value, size)))
    }

    /// Reads the symbol of a code. `codes` comes from [`Huffman::prefixes`].
    #[inline(always)]
    pub(crate) fn symbol(&mut self, table: &Huffman, codes: &[u16]) -> Result<u8, Error> {
        if self.count < 16 {
            self.refill();
        }
        let entry = codes[(self.buffer >> (64 - LOOKUP_BITS)) as usize & (codes.len() - 1)];
        if entry == 0 {
            return self.long_symbol(table);
        }
        self.skip(u32::from(entry & 255));
        Ok((entry >> 8) as u8)
    }

    /// Reads at most 16 bits.
    #[inline(always)]
    pub(crate) fn take(&mut self, size: u32) -> u32 {
        if self.count < size {
            self.refill();
        }
        // In two steps, for a size of 0.
        let value = (self.buffer >> 1 >> (63 - size)) as u32;
        self.skip(size);
        value
    }

    #[cold]
    fn long_symbol(&mut self, table: &Huffman) -> Result<u8, Error> {
        let next = (self.buffer >> 48) as u32;
        let length = (LOOKUP_BITS + 1..=16)
            .find(|&length| next < table.limits[length as usize])
            .ok_or(Error::Corrupt("coefficients"))?;
        self.skip(length);
        let index = (next >> (16 - length)) as i32 + table.offsets[length as usize];
        usize::try_from(index)
            .ok()
            .and_then(|index| table.symbols.get(index).copied())
            .ok_or(Error::Corrupt("coefficients"))
    }
}
