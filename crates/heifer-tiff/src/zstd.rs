//! Zstandard decoder (compression 50000, RFC 8878), without dictionaries.

use crate::deflate::copy;
use crate::error::Error;

/// The largest block, and the most literals in one.
const MAX_BLOCK: usize = 1 << 17;

/// Fills `out` with the content of the frames of `input`.
// shortcut: content checksums are not verified, to add if files that carry them turn up (libtiff
// does not write them).
pub(crate) fn decode(mut input: &[u8], out: &mut [u8]) -> Result<(), Error> {
    let mut decoder = Decoder::default();
    let mut at = 0;
    while at < out.len() {
        let (magic, rest) = input.split_first_chunk::<4>().ok_or(Error::Decompression)?;
        match u32::from_le_bytes(*magic) {
            0xFD2F_B528 => input = decoder.frame(rest, out, &mut at)?,
            // Skippable frames.
            0x184D_2A50..=0x184D_2A5F => {
                let (size, rest) = rest.split_first_chunk::<4>().ok_or(Error::Decompression)?;
                let size = u32::from_le_bytes(*size) as usize;
                input = rest.get(size..).ok_or(Error::Decompression)?;
            }
            _ => return Err(Error::Decompression),
        }
    }
    Ok(())
}

/// What a block may take over from the one before it in its frame.
#[derive(Default)]
struct Decoder {
    huffman: Huffman,
    literal_lengths: Table,
    offsets: Table,
    match_lengths: Table,
    /// The last three offsets.
    recent: [usize; 3],
    literals: Vec<u8>,
}

impl Decoder {
    /// Decodes a frame, and gives what follows it. It stops early once `out` is full.
    fn frame<'a>(
        &mut self,
        input: &'a [u8],
        out: &mut [u8],
        at: &mut usize,
    ) -> Result<&'a [u8], Error> {
        let (&flags, input) = input.split_first().ok_or(Error::Decompression)?;
        let single_segment = flags & 32 != 0;
        // A reserved bit, and the number of a dictionary.
        if flags & 8 != 0 || flags & 3 != 0 {
            return Err(Error::Decompression);
        }
        let content_size = match flags >> 6 {
            0 => usize::from(single_segment),
            size => 1 << size,
        };
        // The size of the window does not matter: the whole output is at hand.
        let header = usize::from(!single_segment) + content_size;
        let mut input = input.get(header..).ok_or(Error::Decompression)?;

        let start = *at;
        self.huffman.ready = false;
        self.literal_lengths.bits = NO_TABLE;
        self.offsets.bits = NO_TABLE;
        self.match_lengths.bits = NO_TABLE;
        self.recent = [1, 4, 8];
        loop {
            let (header, rest) = input.split_first_chunk::<3>().ok_or(Error::Decompression)?;
            let header = u32::from_le_bytes([header[0], header[1], header[2], 0]);
            let size = (header >> 3) as usize;
            let stored = if header >> 1 & 3 == 1 { 1 } else { size };
            let (block, rest) = rest.split_at_checked(stored).ok_or(Error::Decompression)?;
            let room = out.len() - *at;
            match header >> 1 & 3 {
                0 => {
                    let size = size.min(room);
                    out[*at..*at + size].copy_from_slice(&block[..size]);
                    *at += size;
                }
                1 => {
                    let size = size.min(room);
                    out[*at..*at + size].fill(block[0]);
                    *at += size;
                }
                2 if size <= MAX_BLOCK => self.block(block, out, at, start)?,
                _ => return Err(Error::Decompression),
            }
            input = rest;
            if *at == out.len() {
                return Ok(input);
            }
            if header & 1 != 0 {
                break;
            }
        }
        // The checksum.
        let checksum = if flags & 4 != 0 { 4 } else { 0 };
        input.get(checksum..).ok_or(Error::Decompression)
    }

    /// Decodes a compressed block. `start` is where the frame starts in `out`.
    fn block(
        &mut self,
        block: &[u8],
        out: &mut [u8],
        at: &mut usize,
        start: usize,
    ) -> Result<(), Error> {
        let mut buffer = std::mem::take(&mut self.literals);
        let (literals, rest) = self.literals(block, &mut buffer)?;
        self.sequences(rest, literals, out, at, start)?;
        self.literals = buffer;
        Ok(())
    }

    /// Reads the literals of a block, and gives them with what follows them.
    fn literals<'a>(
        &mut self,
        block: &'a [u8],
        buffer: &'a mut Vec<u8>,
    ) -> Result<(&'a [u8], &'a [u8]), Error> {
        let first = *block.first().ok_or(Error::Decompression)?;
        let mut header = [0; 8];
        let available = block.len().min(5);
        header[..available].copy_from_slice(&block[..available]);
        let header = u64::from_le_bytes(header);
        let kind = first & 3;
        let format = first >> 2 & 3;
        if kind < 2 {
            let (length, bits) = match format {
                1 => (2, 12),
                3 => (3, 20),
                _ => (1, 5),
            };
            let size = (header >> if bits == 5 { 3 } else { 4 }) as usize & ((1 << bits) - 1);
            let rest = block.get(length..).ok_or(Error::Decompression)?;
            if kind == 0 {
                return rest.split_at_checked(size).ok_or(Error::Decompression);
            }
            if size > MAX_BLOCK {
                return Err(Error::Decompression);
            }
            let (&value, rest) = rest.split_first().ok_or(Error::Decompression)?;
            buffer.clear();
            buffer.resize(size, value);
            return Ok((buffer, rest));
        }

        let (length, bits) = match format {
            0 | 1 => (3, 10),
            2 => (4, 14),
            _ => (5, 18),
        };
        let mask = (1 << bits) - 1;
        let size = (header >> 4) as usize & mask;
        let compressed = (header >> (4 + bits)) as usize & mask;
        let rest = block.get(length..).ok_or(Error::Decompression)?;
        let (mut data, rest) = rest
            .split_at_checked(compressed)
            .ok_or(Error::Decompression)?;
        if size > MAX_BLOCK {
            return Err(Error::Decompression);
        }
        if kind == 2 {
            data = self.huffman.read(data)?;
        } else if !self.huffman.ready {
            return Err(Error::Decompression);
        }
        buffer.resize(size, 0);
        if format == 0 {
            self.huffman.decode(data, buffer)?;
        } else {
            self.huffman.decode_four(data, buffer)?;
        }
        Ok((buffer, rest))
    }

    /// Reads the sequences of a block and carries them out: some literals, then a match.
    fn sequences(
        &mut self,
        data: &[u8],
        mut literals: &[u8],
        out: &mut [u8],
        position: &mut usize,
        start: usize,
    ) -> Result<(), Error> {
        let mut at = *position;
        let (count, mut data) = match data {
            [0, ..] => (0, &data[1..]),
            [first @ 1..=127, rest @ ..] => (usize::from(*first), rest),
            [first @ 128..=254, second, rest @ ..] => {
                (usize::from(first - 128) << 8 | usize::from(*second), rest)
            }
            [255, second, third, rest @ ..] => (
                usize::from(u16::from_le_bytes([*second, *third])) + 0x7F00,
                rest,
            ),
            _ => return Err(Error::Decompression),
        };
        if count > 0 {
            let (&modes, rest) = data.split_first().ok_or(Error::Decompression)?;
            data = rest;
            for (table, mode, code) in [
                (&mut self.literal_lengths, modes >> 6, &LITERAL_LENGTHS),
                (&mut self.offsets, modes >> 4 & 3, &OFFSETS),
                (&mut self.match_lengths, modes >> 2 & 3, &MATCH_LENGTHS),
            ] {
                data = table.read(data, mode, code)?;
            }
            (at, literals) =
                self.carry_out(data, count, literals, &mut out[start..], at - start)?;
            at += start;
        }
        let taken = literals.len().min(out.len() - at);
        out[at..at + taken].copy_from_slice(&literals[..taken]);
        *position = at + taken;
        Ok(())
    }

    /// Carries out `count` sequences, of which `data` has the numbers, from `at`. Gives where they
    /// end, and the literals left.
    ///
    /// A function of its own, so that more of its values stay in registers.
    #[inline(never)]
    fn carry_out<'a>(
        &mut self,
        data: &[u8],
        count: usize,
        mut literals: &'a [u8],
        out: &mut [u8],
        mut at: usize,
    ) -> Result<(usize, &'a [u8]), Error> {
        let mut bits = Bits::new(data)?;
        bits.refill();
        let mut literal_length = bits.take(self.literal_lengths.bits) as usize;
        let mut offset = bits.take(self.offsets.bits) as usize;
        let mut match_length = bits.take(self.match_lengths.bits) as usize;
        let mut recent = self.recent;
        for index in 0..count {
            let literal_entry = self.literal_lengths.entries[literal_length & 511];
            let offset_entry = self.offsets.entries[offset & 511];
            let match_entry = self.match_lengths.entries[match_length & 511];
            bits.refill();
            let value = bits.value(offset_entry) as usize;
            let length = bits.value(match_entry) as usize;
            bits.count -= u32::from(offset_entry.extra) + u32::from(match_entry.extra);
            let rest = u32::from(literal_entry.extra)
                + u32::from(literal_entry.bits)
                + u32::from(match_entry.bits)
                + u32::from(offset_entry.bits);
            // Nearly never, so that the processor predicts it well.
            if bits.count < rest {
                bits.refill();
            }
            let run = bits.value(literal_entry) as usize;
            if index + 1 < count {
                literal_length = bits.next_state(literal_entry);
                match_length = bits.next_state(match_entry);
                offset = bits.next_state(offset_entry);
                bits.count -= rest;
            } else {
                bits.count -= u32::from(literal_entry.extra);
            }

            let [first, second, third] = recent;
            let distance = if value > 3 {
                recent = [value - 3, first, second];
                value - 3
            } else {
                // Without literals, the last offset would only extend the last match.
                match value - 1 + usize::from(run == 0) {
                    0 => first,
                    1 => {
                        recent = [second, first, third];
                        second
                    }
                    2 => {
                        recent = [third, first, second];
                        third
                    }
                    _ => {
                        let distance = first.wrapping_sub(1);
                        recent = [distance, first, second];
                        distance
                    }
                }
            };

            // Copies of a constant size are much faster; the match overwrites what is too much.
            if run <= 16
                && let (Some(source), Some(target)) = (
                    literals.first_chunk::<16>(),
                    out.get_mut(at..)
                        .and_then(|rest| rest.first_chunk_mut::<16>()),
                )
            {
                *target = *source;
                literals = &literals[run..];
                at += run;
            } else if run + 32 <= literals.len()
                && let Some(target) = out.get_mut(at..at + run + 32)
            {
                let source = literals.as_chunks::<32>().0;
                let target = target.as_chunks_mut::<32>().0;
                for (target, source) in target.iter_mut().zip(source) {
                    *target = *source;
                }
                literals = &literals[run..];
                at += run;
            } else {
                let (source, rest) = literals.split_at_checked(run).ok_or(Error::Decompression)?;
                let taken = run.min(out.len() - at);
                out[at..at + taken].copy_from_slice(&source[..taken]);
                literals = rest;
                at += taken;
            }
            if distance == 0 || distance > at {
                return Err(Error::Decompression);
            }
            let end = at + length;
            if end + 32 <= out.len() {
                copy(out, at, distance, end);
            } else {
                let end = end.min(out.len());
                for to in at..end {
                    out[to] = out[to - distance];
                }
                if end == out.len() {
                    return Ok((end, &[]));
                }
            }
            at = end;
        }
        self.recent = recent;
        if bits.overrun() {
            return Err(Error::Decompression);
        }
        Ok((at, literals))
    }
}

/// Bits read from the end of the data to its start.
#[derive(Clone, Copy)]
struct Bits<'a> {
    /// What is not in the buffer yet.
    data: &'a [u8],
    /// The next bits, from the highest one down.
    buffer: u64,
    count: u32,
    /// Bytes made up before the start of the data.
    missing: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Result<Self, Error> {
        // The highest bit set in the last byte is only there to mark the end.
        let last = *data.last().ok_or(Error::Decompression)?;
        if last == 0 {
            return Err(Error::Decompression);
        }
        Ok(Self::with_left(
            data,
            data.len() * 8 - last.leading_zeros() as usize - 1,
        ))
    }

    /// Reads the first `left` bits of the data.
    fn with_left(data: &'a [u8], left: usize) -> Self {
        let size = left.div_ceil(8);
        let mut bits = Self {
            data: &data[..size],
            buffer: 0,
            count: 0,
            missing: 0,
        };
        bits.refill();
        bits.skip((size * 8 - left) as u32);
        bits
    }

    /// Makes at least 56 bits available.
    #[inline(always)]
    fn refill(&mut self) {
        if let Some(bytes) = self.data.last_chunk::<8>() {
            self.buffer |= u64::from_le_bytes(*bytes) >> (self.count & 63);
            self.data = &self.data[..self.data.len() - ((63 - self.count) >> 3) as usize];
            self.count |= 56;
        } else {
            *self = self.refilled_at_start();
        }
    }

    #[cold]
    fn refilled_at_start(mut self) -> Self {
        while self.count < 56 {
            if let Some((&byte, rest)) = self.data.split_last() {
                self.buffer |= u64::from(byte) << (56 - self.count);
                self.data = rest;
            } else {
                self.missing += 1;
            }
            self.count += 8;
        }
        self
    }

    #[inline(always)]
    fn skip(&mut self, bits: u32) {
        self.buffer <<= bits & 63;
        self.count -= bits;
    }

    #[inline(always)]
    fn take(&mut self, bits: u32) -> u32 {
        self.count -= bits;
        self.shift_out(bits)
    }

    /// Takes bits that `count` still has: the caller subtracts those of several numbers at once.
    #[inline(always)]
    fn shift_out(&mut self, bits: u32) -> u32 {
        // In two steps, for a size of 0.
        let value = (self.buffer >> 1 >> (63 - (bits & 63))) as u32;
        self.buffer <<= bits & 63;
        value
    }

    /// The number that a table entry stands for. `count` stays as it is.
    #[inline(always)]
    fn value(&mut self, entry: Entry) -> u32 {
        entry.base.wrapping_add(self.shift_out(entry.extra.into()))
    }

    /// The state after that of a table entry. `count` stays as it is.
    #[inline(always)]
    fn next_state(&mut self, entry: Entry) -> usize {
        usize::from(entry.next) + self.shift_out(entry.bits.into()) as usize
    }

    /// Bits left, negative if more were consumed than there are.
    fn left(&self) -> i64 {
        self.data.len() as i64 * 8 + i64::from(self.count) - i64::from(self.missing) * 8
    }

    fn overrun(&self) -> bool {
        self.left() < 0
    }
}

// --- Literals ------------------------------------------------------------------------------

/// The longest code of a literal.
const HUFFMAN_BITS: u32 = 11;

/// Four times this many bits are at most what a refill gives.
const PAIR_BITS: u32 = 12;

struct Huffman {
    /// For the next `HUFFMAN_BITS` bits, a symbol in the high byte and the length of its code.
    table: [u16; 1 << HUFFMAN_BITS],
    /// Whether there is a table.
    ready: bool,
    /// For the next `PAIR_BITS` bits, one or two symbols: the length of their codes in the low byte,
    /// the symbols in the next two, and their size in bits in the high one.
    pairs: [u32; 1 << PAIR_BITS],
    pairs_ready: bool,
}

impl Default for Huffman {
    fn default() -> Self {
        Self {
            table: [0; 1 << HUFFMAN_BITS],
            ready: false,
            pairs: [0; 1 << PAIR_BITS],
            pairs_ready: false,
        }
    }
}

impl Huffman {
    /// Reads the code, and gives what follows it.
    fn read<'a>(&mut self, data: &'a [u8]) -> Result<&'a [u8], Error> {
        let (&header, data) = data.split_first().ok_or(Error::Decompression)?;
        let mut weights = [0u8; 256];
        let mut count = 0;
        let rest;
        if header < 128 {
            let (compressed, after) = data
                .split_at_checked(header.into())
                .ok_or(Error::Decompression)?;
            rest = after;
            let mut table = Table::default();
            let mut bits = Bits::new(table.read(compressed, 2, &WEIGHTS)?)?;
            let mut states = [0; 2];
            for state in &mut states {
                *state = bits.take(table.bits) as usize;
            }
            // Two states take turns until the bits run out; the other one then has a last symbol.
            loop {
                let entry = table.entries[states[0] & 511];
                let weight = weights.get_mut(count).ok_or(Error::Decompression)?;
                *weight = entry.base as u8;
                count += 1;
                bits.refill();
                states[0] = bits.next_state(entry);
                bits.count -= u32::from(entry.bits);
                states.swap(0, 1);
                if bits.overrun() {
                    let weight = weights.get_mut(count).ok_or(Error::Decompression)?;
                    *weight = table.entries[states[0] & 511].base as u8;
                    count += 1;
                    break;
                }
            }
        } else {
            count = usize::from(header - 127);
            let (bytes, after) = data
                .split_at_checked(count.div_ceil(2))
                .ok_or(Error::Decompression)?;
            rest = after;
            for (pair, byte) in weights.chunks_exact_mut(2).zip(bytes) {
                pair.copy_from_slice(&[byte >> 4, byte & 15]);
            }
            weights[count] = 0;
        }

        // The last weight is what makes the code complete.
        let mut total = 0u32;
        for &weight in &weights[..count] {
            if u32::from(weight) > HUFFMAN_BITS {
                return Err(Error::Decompression);
            }
            total += 1 << weight >> 1;
        }
        if total == 0 || count > 255 {
            return Err(Error::Decompression);
        }
        let bits = total.ilog2() + 1;
        let left = (1 << bits) - total;
        if bits > HUFFMAN_BITS || !left.is_power_of_two() {
            return Err(Error::Decompression);
        }
        weights[count] = left.ilog2() as u8 + 1;

        // The codes go from the longest to the shortest, then by symbol.
        let mut starts = [0; 16];
        for &weight in &weights[..=count] {
            starts[(usize::from(weight) + 1) & 15] += 1 << weight >> 1 << (HUFFMAN_BITS - bits);
        }
        for weight in 1..16 {
            starts[weight] += starts[weight - 1];
        }
        for (symbol, &weight) in weights[..=count].iter().enumerate() {
            if weight != 0 {
                let start = &mut starts[usize::from(weight & 15)];
                let end = *start + (1 << (weight - 1) << (HUFFMAN_BITS - bits));
                let entry = (symbol as u16) << 8 | (bits + 1 - u32::from(weight)) as u16;
                self.table
                    .get_mut(*start..end)
                    .ok_or(Error::Decompression)?
                    .fill(entry);
                *start = end;
            }
        }
        self.ready = true;
        self.pairs_ready = false;
        Ok(rest)
    }

    /// Makes `pairs` from `table`.
    fn make_pairs(&mut self) {
        let look = |index: usize| {
            let entry = u32::from(
                self.table[index >> (PAIR_BITS - HUFFMAN_BITS) & ((1 << HUFFMAN_BITS) - 1)],
            );
            (entry >> 8, entry & 63)
        };
        for (index, pair) in self.pairs.iter_mut().enumerate() {
            let (first, length) = look(index);
            let (second, more) = look(index << length);
            *pair = if length + more <= PAIR_BITS {
                (length + more) | first << 8 | second << 16 | 16 << 24
            } else {
                length | first << 8 | 8 << 24
            };
        }
        self.pairs_ready = true;
    }

    /// Reads four times one or two symbols to the start of `out`, and gives how many there are.
    #[inline(always)]
    fn pairs(&self, buffer: &mut u64, out: &mut [u8; 8]) -> usize {
        let (mut symbols, mut size) = (0, 0);
        for _ in 0..4 {
            let entry = self.pairs[(*buffer >> (64 - PAIR_BITS)) as usize];
            *buffer <<= entry & 63;
            symbols |= u64::from(entry >> 8 & 0xFFFF) << (size & 63);
            size += entry >> 24;
        }
        *out = symbols.to_le_bytes();
        size as usize / 8
    }

    #[inline(always)]
    fn symbol(&self, buffer: &mut u64) -> (u8, u32) {
        let entry = self.table[(*buffer >> (64 - HUFFMAN_BITS)) as usize];
        let length = u32::from(entry & 63);
        *buffer <<= length;
        ((entry >> 8) as u8, length)
    }

    fn decode(&self, data: &[u8], out: &mut [u8]) -> Result<(), Error> {
        self.finish(Bits::new(data)?, out)
    }

    /// Decodes the rest of a stream.
    fn finish(&self, mut bits: Bits<'_>, out: &mut [u8]) -> Result<(), Error> {
        for symbols in out.chunks_mut(5) {
            bits.refill();
            for symbol in symbols {
                let length;
                (*symbol, length) = self.symbol(&mut bits.buffer);
                bits.count -= length;
            }
        }
        if bits.left() != 0 {
            return Err(Error::Decompression);
        }
        Ok(())
    }

    /// Decodes four streams at once, a quarter of the literals each.
    fn decode_four(&mut self, data: &[u8], out: &mut [u8]) -> Result<(), Error> {
        let (sizes, data) = data.split_first_chunk::<6>().ok_or(Error::Decompression)?;
        let out_len = out.len();
        let quarter = out_len.div_ceil(4);
        if out_len < 3 * quarter {
            return Err(Error::Decompression);
        }
        let mut starts = [0; 4];
        let mut streams = [Stream::default(); 4];
        let mut end = 0;
        for index in 0..4 {
            starts[index] = end;
            end = match sizes.as_chunks::<2>().0.get(index) {
                Some(&size) => end + usize::from(u16::from_le_bytes(size)),
                None => data.len(),
            };
            let stream = data.get(starts[index]..end).ok_or(Error::Decompression)?;
            let last = *stream.last().ok_or(Error::Decompression)?;
            if last == 0 {
                return Err(Error::Decompression);
            }
            // The highest bit set in the last byte is only there to mark the end.
            streams[index] = Stream {
                end,
                buffer: 1 << (last.leading_zeros() + 1),
            };
        }
        let (out_a, rest) = out.split_at_mut(quarter);
        let (out_b, rest) = rest.split_at_mut(quarter);
        let (out_c, out_d) = rest.split_at_mut(quarter);

        let [mut a, mut b, mut c, mut d] = streams;
        let mut done = [0; 4];
        // A damaged stream may go on in the one before it, which shows below.
        let refill = |[a, b, c, d]: [&mut Stream; 4]| {
            a.refill(data) && b.refill(data) && c.refill(data) && d.refill(data)
        };
        // A table of pairs takes time to make, and few long codes go by two.
        if out_a.len() >= 1 << 12 && data.len() * 16 < out_len * 13 {
            if !self.pairs_ready {
                self.make_pairs();
            }
            while let (Some(to_a), Some(to_b), Some(to_c), Some(to_d)) = (
                eight(out_a, done[0]),
                eight(out_b, done[1]),
                eight(out_c, done[2]),
                eight(out_d, done[3]),
            ) && refill([&mut a, &mut b, &mut c, &mut d])
            {
                done[0] += self.pairs(&mut a.buffer, to_a);
                done[1] += self.pairs(&mut b.buffer, to_b);
                done[2] += self.pairs(&mut c.buffer, to_c);
                done[3] += self.pairs(&mut d.buffer, to_d);
            }
        } else {
            // The last quarter is the shortest.
            let targets = out_d.as_chunks_mut::<5>().0.iter_mut();
            let targets = targets.zip(out_a.as_chunks_mut::<5>().0);
            let targets = targets.zip(out_b.as_chunks_mut::<5>().0);
            let targets = targets.zip(out_c.as_chunks_mut::<5>().0);
            for (((out_d, out_a), out_b), out_c) in targets {
                if !refill([&mut a, &mut b, &mut c, &mut d]) {
                    break;
                }
                // 5 symbols take 55 bits.
                for index in 0..5 {
                    out_a[index] = self.symbol(&mut a.buffer).0;
                    out_b[index] = self.symbol(&mut b.buffer).0;
                    out_c[index] = self.symbol(&mut c.buffer).0;
                    out_d[index] = self.symbol(&mut d.buffer).0;
                }
                done = done.map(|done| done + 5);
            }
        }
        for (((stream, start), out), done) in [a, b, c, d]
            .into_iter()
            .zip(starts)
            .zip([out_a, out_b, out_c, out_d])
            .zip(done)
        {
            let left = (stream.end * 8 - stream.buffer.trailing_zeros() as usize)
                .checked_sub(start * 8)
                .ok_or(Error::Decompression)?;
            self.finish(Bits::with_left(&data[start..], left), &mut out[done..])?;
        }
        Ok(())
    }
}

/// The 8 bytes from `at` on.
#[inline(always)]
fn eight(out: &mut [u8], at: usize) -> Option<&mut [u8; 8]> {
    out.get_mut(at..)?.first_chunk_mut()
}

/// One of four streams of literals, read from its end to its start.
#[derive(Clone, Copy, Default)]
struct Stream {
    /// Where the bytes of the buffer end in the data.
    end: usize,
    /// The next bits, from the highest one down. The lowest bit set marks the end of the buffer:
    /// below it are as many zeros as bits were consumed.
    buffer: u64,
}

impl Stream {
    /// Makes 56 bits available, unless the data has fewer than that.
    #[inline(always)]
    fn refill(&mut self, data: &[u8]) -> bool {
        let consumed = self.buffer.trailing_zeros();
        let end = self.end - (consumed >> 3) as usize;
        let Some(bytes) = data.get(..end).and_then(|data| data.last_chunk::<8>()) else {
            return false;
        };
        self.end = end;
        self.buffer = (u64::from_le_bytes(*bytes) | 1) << (consumed & 7);
        true
    }
}

// --- Numbers -------------------------------------------------------------------------------

/// A state of an FSE table.
#[derive(Clone, Copy, Default)]
struct Entry {
    /// The number of the symbol is `base` plus `extra` bits.
    base: u32,
    /// The next state is `next` plus `bits` bits.
    next: u16,
    extra: u8,
    bits: u8,
}

const NO_TABLE: u32 = u32::MAX;

struct Table {
    entries: [Entry; 512],
    /// Bits of a state, or `NO_TABLE`.
    bits: u32,
}

impl Default for Table {
    fn default() -> Self {
        Self {
            entries: [Entry::default(); 512],
            bits: NO_TABLE,
        }
    }
}

/// A kind of number.
struct Code {
    /// Its usual distribution, and the bits of the states for it.
    usual: &'static [i16],
    usual_bits: u32,
    max_bits: u32,
    symbols: usize,
    /// The first number and the extra bits of a symbol.
    number: fn(u32) -> (u32, u8),
}

const LITERAL_LENGTHS: Code = Code {
    usual: &[
        4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1,
        1, 1, -1, -1, -1, -1,
    ],
    usual_bits: 6,
    max_bits: 9,
    symbols: 36,
    number: |symbol| match symbol {
        0..16 => (symbol, 0),
        16..20 => (16 + 2 * (symbol - 16), 1),
        20..22 => (24 + 4 * (symbol - 20), 2),
        22..24 => (32 + 8 * (symbol - 22), 3),
        24 => (48, 4),
        _ => (64 << (symbol - 25), symbol as u8 - 19),
    },
};

const MATCH_LENGTHS: Code = Code {
    usual: &[
        1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
    ],
    usual_bits: 6,
    max_bits: 9,
    symbols: 53,
    number: |symbol| match symbol {
        0..32 => (symbol + 3, 0),
        32..36 => (35 + 2 * (symbol - 32), 1),
        36..38 => (43 + 4 * (symbol - 36), 2),
        38..40 => (51 + 8 * (symbol - 38), 3),
        40..42 => (67 + 16 * (symbol - 40), 4),
        42 => (99, 5),
        _ => ((128 << (symbol - 43)) + 3, symbol as u8 - 36),
    },
};

const OFFSETS: Code = Code {
    usual: &[
        1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
    ],
    usual_bits: 5,
    max_bits: 8,
    symbols: 32,
    number: |symbol| (1 << symbol, symbol as u8),
};

/// The weights of a Huffman code.
const WEIGHTS: Code = Code {
    usual: &[],
    usual_bits: 0,
    max_bits: 6,
    symbols: 13,
    number: |symbol| (symbol, 0),
};

impl Table {
    /// Reads a table, and gives what follows it.
    fn read<'a>(&mut self, data: &'a [u8], mode: u8, code: &Code) -> Result<&'a [u8], Error> {
        match mode {
            0 => {
                self.build(code.usual, code.usual_bits, code)?;
                Ok(data)
            }
            1 => {
                let (&symbol, rest) = data.split_first().ok_or(Error::Decompression)?;
                if usize::from(symbol) >= code.symbols {
                    return Err(Error::Decompression);
                }
                let (base, extra) = (code.number)(symbol.into());
                self.entries[0] = Entry {
                    base,
                    extra,
                    ..Entry::default()
                };
                self.bits = 0;
                Ok(rest)
            }
            2 => {
                let mut counts = [0i16; 53];
                let (bits, rest) = read_counts(data, &mut counts[..code.symbols], code.max_bits)?;
                self.build(&counts[..code.symbols], bits, code)?;
                Ok(rest)
            }
            _ if self.bits == NO_TABLE => Err(Error::Decompression),
            _ => Ok(data),
        }
    }

    /// Fills the table for symbols that take `counts` states each; -1 stands for less than one.
    fn build(&mut self, counts: &[i16], bits: u32, code: &Code) -> Result<(), Error> {
        let size = 1usize << bits;
        let mut symbols = [0u8; 512];
        let mut high = size;
        for (symbol, &count) in counts.iter().enumerate() {
            if count < 0 {
                high = high.checked_sub(1).ok_or(Error::Decompression)?;
                symbols[high] = symbol as u8;
            }
        }
        let mut position = 0;
        for (symbol, &count) in counts.iter().enumerate() {
            for _ in 0..count.max(0) {
                symbols[position] = symbol as u8;
                loop {
                    position = (position + (size >> 1) + (size >> 3) + 3) & (size - 1);
                    if position < high {
                        break;
                    }
                }
            }
        }
        let mut next = [0u16; 53];
        for (next, count) in next.iter_mut().zip(counts) {
            *next = count.unsigned_abs();
        }
        for (entry, &symbol) in self.entries[..size].iter_mut().zip(&symbols) {
            let next = &mut next[usize::from(symbol)];
            let length = bits - u32::from(*next).max(1).ilog2();
            let (base, extra) = (code.number)(symbol.into());
            *entry = Entry {
                base,
                next: ((*next << length) as usize).wrapping_sub(size) as u16,
                extra,
                bits: length as u8,
            };
            *next += 1;
        }
        self.bits = bits;
        Ok(())
    }
}

/// Reads how many states each symbol has. Gives the bits of the states, and what follows.
fn read_counts<'a>(
    data: &'a [u8],
    counts: &mut [i16],
    max_bits: u32,
) -> Result<(u32, &'a [u8]), Error> {
    let mut position = 0;
    // LSB-first bits, zeros after the end.
    let mut take = |bits: usize, consume: &dyn Fn(u32) -> usize| {
        let mut word = [0; 4];
        let start = (position / 8).min(data.len());
        let available = data.len().min(start + 4) - start;
        word[..available].copy_from_slice(&data[start..start + available]);
        let value = u32::from_le_bytes(word) >> (position % 8) & ((1 << bits) - 1);
        position += consume(value);
        (value, position)
    };
    let bits = take(4, &|_| 4).0 + 5;
    if bits > max_bits {
        return Err(Error::Decompression);
    }
    let mut left = 1i32 << bits;
    let mut symbol = 0;
    let mut end = 4;
    while left > 0 {
        // A value of 0 to `left + 1`: the lowest ones take one bit less.
        let size = (left + 1).ilog2() + 1;
        let half = 1u32 << (size - 1);
        let short = 2 * half - 1 - (left as u32 + 1);
        let is_short = |value: u32| value & (half - 1) < short;
        let (mut value, position) = take(size as usize, &|value| {
            size as usize - usize::from(is_short(value))
        });
        end = position;
        if is_short(value) {
            value &= half - 1;
        } else if value >= half {
            value -= short;
        }
        let count = value as i16 - 1;
        *counts.get_mut(symbol).ok_or(Error::Decompression)? = count;
        symbol += 1;
        left -= i32::from(count).abs();
        if count == 0 {
            loop {
                let (zeros, position) = take(2, &|_| 2);
                end = position;
                symbol += zeros as usize;
                if zeros != 3 {
                    break;
                }
            }
        }
    }
    if left != 0 {
        return Err(Error::Decompression);
    }
    let rest = data.get(end.div_ceil(8)..).ok_or(Error::Decompression)?;
    Ok((bits, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stream of the codes of `symbols`.
    fn stream(huffman: &Huffman, symbols: &[u8]) -> Vec<u8> {
        let mut bits = vec![1];
        for &symbol in symbols {
            let mut codes = huffman.table.iter().enumerate();
            let (index, entry) = codes
                .find(|(_, entry)| (*entry >> 8) as u8 == symbol)
                .unwrap();
            bits.extend((0..entry & 63).map(|bit| (index >> (10 - bit) & 1) as u8));
        }
        let mut padded = vec![0; bits.len().next_multiple_of(8) - bits.len()];
        padded.extend(bits);
        let bytes = padded.chunks(8).rev();
        bytes
            .map(|bits| bits.iter().fold(0, |byte, bit| byte << 1 | bit))
            .collect()
    }

    #[test]
    fn literals_go_one_by_one_and_by_pairs() {
        let mut huffman = Huffman::default();
        // Codes of 1 to 10 bits, for 11 symbols.
        huffman.read(&[137, 0xA9, 0x87, 0x65, 0x43, 0x21]).unwrap();
        let mut random = 1u32;
        let mut next = || {
            random = random.wrapping_mul(1_103_515_245).wrapping_add(12345);
            random >> 16
        };
        for size in [6, 7, 41, 1000, 16_381, 16_384, 40_003] {
            let literals: Vec<u8> = (0..size).map(|_| (next() % 11) as u8).collect();
            let quarter = literals.len().div_ceil(4);
            let streams: Vec<_> = (literals.chunks(quarter))
                .map(|symbols| stream(&huffman, symbols))
                .collect();
            if streams.len() < 4 {
                continue;
            }
            let mut data = Vec::new();
            for stream in &streams[..3] {
                data.extend((stream.len() as u16).to_le_bytes());
            }
            data.extend(streams.concat());
            huffman.pairs_ready = false;
            let mut out = vec![0; literals.len()];
            huffman.decode_four(&data, &mut out).unwrap();
            assert!(out == literals, "{size} literals");
            assert_eq!(huffman.pairs_ready, size > 16_380);

            // Damaged streams are errors, or what one stream at a time gives.
            for _ in 0..30 {
                let mut data = data.clone();
                let at = 6 + next() as usize % (data.len() - 6);
                data[at] ^= 1 << (next() % 8);
                let mut expected = vec![0; literals.len()];
                let mut start = 6;
                let valid =
                    (streams.iter().zip(expected.chunks_mut(quarter))).all(|(stream, expected)| {
                        start += stream.len();
                        let data = &data[start - stream.len()..start];
                        huffman.decode(data, expected).is_ok()
                    });
                assert_eq!(huffman.decode_four(&data, &mut out).is_ok(), valid);
                assert!(!valid || out == expected);
            }
        }
    }
}
