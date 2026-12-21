//! Prefix codes (RFC 9649 §3.7.2): reading code lengths and building lookup tables.

use super::bits::BitReader;
use crate::Error;

/// Longest prefix code, in bits.
const MAX_LENGTH: usize = 15;
/// Largest alphabet: 256 literals, 24 lengths, and a colour cache of 2^11 entries.
pub(super) const MAX_ALPHABET: usize = 256 + 24 + (1 << 11);

/// Order in which the lengths of the code length code are stored.
const LENGTH_CODE_ORDER: [usize; 19] = [
    17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
];

/// Set in a root entry that points to a second-level table: the value is the table's offset from
/// the root, the length its number of index bits.
const SUBTABLE: u32 = 0x80;

/// A decoded table entry: `value << 8 | length of the code`.
#[derive(Clone, Copy)]
pub(super) struct Entry(u32);

impl Entry {
    #[inline(always)]
    pub fn value(self) -> u32 {
        self.0 >> 8
    }

    #[inline(always)]
    pub fn length(self) -> u32 {
        self.0 & 0x7F
    }

    /// Whether the code is longer than the index of the root table.
    #[inline(always)]
    pub fn is_long(self) -> bool {
        self.0 & SUBTABLE != 0
    }
}

/// Place of a lookup table in the shared vector of entries.
#[derive(Clone, Copy, Default)]
pub(super) struct Table {
    pub start: usize,
    pub root_bits: u32,
    pub len: usize,
}

impl Table {
    /// The entries of this table, root first.
    #[inline(always)]
    pub fn entries<'a>(&self, all: &'a [Entry]) -> &'a [Entry] {
        &all[self.start..self.start + self.len]
    }
}

/// Entry of the code at the start of `bits`, in a table whose root has `root_bits` index bits.
#[inline(always)]
pub(super) fn lookup(entries: &[Entry], root_bits: u32, bits: u64) -> Entry {
    let entry = entries[(bits & ((1 << root_bits) - 1)) as usize];
    if entry.is_long() {
        return lookup_long(entries, entry, root_bits, bits);
    }
    entry
}

/// Follows a root entry to its second-level table.
#[inline(always)]
pub(super) fn lookup_long(entries: &[Entry], entry: Entry, root_bits: u32, bits: u64) -> Entry {
    let index = (bits >> root_bits) & ((1 << entry.length()) - 1);
    entries[entry.value() as usize + index as usize]
}

/// Number of codes of each length.
type Counts = [u32; MAX_LENGTH + 1];

/// The code lengths of one alphabet, checked to form a complete code.
pub(super) struct CodeLengths {
    lengths: [u8; MAX_ALPHABET],
    size: usize,
    counts: Counts,
    /// The symbol of a code that has only one, which takes no bits.
    single: Option<u32>,
}

impl CodeLengths {
    pub fn new() -> Self {
        Self {
            lengths: [0; MAX_ALPHABET],
            size: 0,
            counts: [0; MAX_LENGTH + 1],
            single: None,
        }
    }

    /// Reads the code lengths of an alphabet of `size` symbols.
    pub fn read(&mut self, reader: &mut BitReader, size: usize) -> Result<(), Error> {
        self.size = size;
        self.lengths[..size].fill(0);
        if reader.flag() {
            let two_symbols = reader.flag();
            let first_bits = if reader.flag() { 8 } else { 1 };
            let first = reader.read(first_bits) as usize;
            let second = two_symbols.then(|| reader.read(8) as usize);
            for symbol in std::iter::once(first).chain(second) {
                // The distance alphabet has fewer symbols than these fields can name.
                if symbol < size {
                    self.lengths[symbol] = 1;
                }
            }
        } else {
            self.read_normal(reader)?;
        }
        reader.check()?;
        self.validate()
    }

    fn read_normal(&mut self, reader: &mut BitReader) -> Result<(), Error> {
        let mut code = Self::new();
        code.size = LENGTH_CODE_ORDER.len();
        let stored = 4 + reader.read(4) as usize;
        for &symbol in &LENGTH_CODE_ORDER[..stored] {
            code.lengths[symbol] = reader.read(3) as u8;
        }
        code.validate()?;
        // Lengths of the code length code take 3 bits, so the root holds every code.
        let mut entries = Vec::with_capacity(1 << 7);
        let table = code.build(7, &mut entries);

        let mut tokens = self.size;
        if reader.flag() {
            let bits = 2 + 2 * reader.read(3);
            tokens = 2 + reader.read(bits) as usize;
            if tokens > self.size {
                return Err(Error::Invalid("too many code lengths"));
            }
        }
        let mut previous = 8;
        let mut symbol = 0;
        while symbol < self.size && tokens > 0 {
            tokens -= 1;
            reader.refill();
            let entry = lookup(&entries, table.root_bits, reader.peek());
            reader.consume(entry.length());
            let (value, repeat) = match entry.value() {
                16 => (previous, 3 + reader.take(2)),
                17 => (0, 3 + reader.take(3)),
                18 => (0, 11 + reader.take(7)),
                length => {
                    if length != 0 {
                        previous = length as u8;
                    }
                    (length as u8, 1)
                }
            };
            let end = symbol + repeat as usize;
            self.lengths[..self.size]
                .get_mut(symbol..end)
                .ok_or(Error::Invalid("code lengths run past the alphabet"))?
                .fill(value);
            symbol = end;
        }
        Ok(())
    }

    /// Counts the lengths and checks that the code is complete.
    fn validate(&mut self) -> Result<(), Error> {
        self.counts = [0; MAX_LENGTH + 1];
        for &length in &self.lengths[..self.size] {
            self.counts[usize::from(length)] += 1;
        }
        self.single = None;
        let used = self.size as u32 - self.counts[0];
        if used == 1 {
            self.single = self.lengths[..self.size]
                .iter()
                .position(|&length| length != 0)
                .map(|symbol| symbol as u32);
            return Ok(());
        }
        let space: u32 = (1..=MAX_LENGTH)
            .map(|length| self.counts[length] << (MAX_LENGTH - length))
            .sum();
        if space != 1 << MAX_LENGTH {
            return Err(Error::Invalid("incomplete prefix code"));
        }
        Ok(())
    }

    /// The only symbol of the alphabet in use, if there is just one.
    pub fn single(&self) -> Option<u32> {
        self.single
    }

    /// Length of the longest code: 0 for a single symbol.
    pub fn longest(&self) -> u32 {
        if self.single.is_some() {
            return 0;
        }
        (1..=MAX_LENGTH)
            .rev()
            .find(|&length| self.counts[length] != 0)
            .unwrap_or(0) as u32
    }

    /// Appends to `entries` a two-level table whose root is indexed by at most `max_root` bits.
    pub fn build(&self, max_root: u32, entries: &mut Vec<Entry>) -> Table {
        let start = entries.len();
        let longest = self.longest();
        let root_bits = longest.min(max_root);
        if let Some(symbol) = self.single {
            entries.push(Entry(symbol << 8));
            return Table {
                start,
                root_bits: 0,
                len: 1,
            };
        }

        // Symbols in the order of their codes: by length, then by value.
        let mut next = [0usize; MAX_LENGTH + 2];
        for length in 1..=MAX_LENGTH {
            next[length + 1] = next[length] + self.counts[length] as usize;
        }
        let mut sorted = [0u16; MAX_ALPHABET];
        let used = next[MAX_LENGTH + 1];
        for (symbol, &length) in self.lengths[..self.size].iter().enumerate() {
            if length != 0 {
                let place = &mut next[usize::from(length)];
                sorted[*place] = symbol as u16;
                *place += 1;
            }
        }
        let mut sorted = sorted[..used].iter();

        // `code` is bit-reversed, like the bits of the stream. The root doubles in size at each
        // length, which repeats the entries of the shorter codes.
        let mut code = 0usize;
        let mut remaining = self.counts;
        entries.push(Entry(0));
        for length in 1..=root_bits {
            entries.extend_from_within(start..);
            for &symbol in sorted.by_ref().take(remaining[length as usize] as usize) {
                entries[start + code] = Entry(u32::from(symbol) << 8 | length);
                code = next_code(code, length);
            }
        }
        let root_mask = (1 << root_bits) - 1;
        let mut length = root_bits + 1;
        let mut subtable = (usize::MAX, 0, 0);
        for &symbol in sorted {
            while remaining[length as usize] == 0 {
                length += 1;
            }
            let root = code & root_mask;
            if subtable.0 != root {
                // Just large enough for the codes left under this root entry.
                let mut bits = length - root_bits;
                let mut space = 1i32 << bits;
                while root_bits + bits < longest {
                    space -= remaining[(root_bits + bits) as usize] as i32;
                    if space <= 0 {
                        break;
                    }
                    bits += 1;
                    space <<= 1;
                }
                let offset = entries.len() - start;
                entries.resize(entries.len() + (1 << bits), Entry(0));
                entries[start + root] = Entry((offset as u32) << 8 | SUBTABLE | bits);
                subtable = (root, offset, bits);
            }
            let (_, offset, bits) = subtable;
            let entry = Entry(u32::from(symbol) << 8 | length);
            let table = &mut entries[start + offset..][..1 << bits];
            for slot in table[code >> root_bits..]
                .iter_mut()
                .step_by(1 << (length - root_bits))
            {
                *slot = entry;
            }
            remaining[length as usize] -= 1;
            code = next_code(code, length);
        }
        Table {
            start,
            root_bits,
            len: entries.len() - start,
        }
    }
}

/// Adds one to a bit-reversed code of `length` bits; the last code of all wraps to 0.
#[inline]
fn next_code(code: usize, length: u32) -> usize {
    let zeros = !code & ((1 << length) - 1);
    if zeros == 0 {
        return 0;
    }
    let top = 1 << zeros.ilog2();
    (code & (top - 1)) | top
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(lengths: &[u8]) -> Result<CodeLengths, Error> {
        let mut code = CodeLengths::new();
        code.size = lengths.len();
        code.lengths[..lengths.len()].copy_from_slice(lengths);
        code.validate().map(|()| code)
    }

    /// Every code word, at every root size, decodes to its symbol.
    #[test]
    fn tables_decode_every_code() {
        let mut long: Vec<u8> = (1..=15).collect();
        long.push(15);
        let mut mixed = vec![9u8; 512 - 64];
        mixed.extend([5, 5, 6, 7, 8, 8]);
        // 448/512 + 2/32 + 1/64 + 1/128 + 2/256 = 1 - 1/32: completed by one more 5-bit code.
        mixed.push(5);
        for lengths in [&long[..], &mixed, &[2, 0, 2, 1], &[3; 8]] {
            let code = code(lengths).unwrap();
            for root in 1..=11 {
                let mut entries = vec![Entry(0xDEAD)];
                let table = code.build(root, &mut entries);
                let entries = table.entries(&entries);
                let mut word = 0u32;
                for length in 1..=15u8 {
                    word <<= 1;
                    for symbol in (0..lengths.len()).filter(|&s| lengths[s] == length) {
                        let reversed = word.reverse_bits() >> (32 - u32::from(length));
                        for high in [0, u64::MAX << length] {
                            let entry =
                                lookup(entries, table.root_bits, u64::from(reversed) | high);
                            assert_eq!(entry.value(), symbol as u32);
                            assert_eq!(entry.length(), u32::from(length));
                        }
                        word += 1;
                    }
                }
            }
        }
    }

    #[test]
    fn bad_codes_are_rejected() {
        for lengths in [&[0u8, 0, 0][..], &[1, 1, 1], &[1, 2], &[2, 2, 2]] {
            assert!(code(lengths).is_err(), "{lengths:?}");
        }
        assert_eq!(code(&[0, 0, 7]).unwrap().single(), Some(2));
    }
}
