//! The coded data of whole files: which scans they have, and what is in each one.

use std::ops::Range;

use crate::Error;
use crate::decode::ZIGZAG;
use crate::encode::{Bits, Block, Coder, Codes, HUFFMAN, Output, codes, write_huffman, write_scan};
use crate::parallel::{for_each, threads};
use crate::write_blocks::Picture;
use crate::write_huffman::{Counts, table};

/// A part of the coefficients (T.81 annex G.1.1).
pub(crate) struct Scan {
    components: Range<u8>,
    /// The first and the last coefficient, in zigzag order.
    first: u8,
    last: u8,
    /// How many low bits were left out before this scan (0 if it is the first one for these
    /// coefficients), and how many are left out after it.
    before: u8,
    after: u8,
}

const fn scan(components: Range<u8>, [first, last]: [u8; 2], [before, after]: [u8; 2]) -> Scan {
    Scan {
        components,
        first,
        last,
        before,
        after,
    }
}

/// The scans of a file. Progressive ones are those of libjpeg: a rough image first, then the low
/// bits. Chroma is small, and is not split by frequency.
pub(crate) fn scans(colour: bool, progressive: bool) -> Vec<Scan> {
    match (progressive, colour) {
        (false, _) => vec![scan(0..if colour { 3 } else { 1 }, [0, 63], [0, 0])],
        (true, false) => vec![
            scan(0..1, [0, 0], [0, 1]),
            scan(0..1, [1, 5], [0, 2]),
            scan(0..1, [6, 63], [0, 2]),
            scan(0..1, [1, 63], [2, 1]),
            scan(0..1, [0, 0], [1, 0]),
            scan(0..1, [1, 63], [1, 0]),
        ],
        (true, true) => vec![
            scan(0..3, [0, 0], [0, 1]),
            scan(0..1, [1, 5], [0, 2]),
            scan(2..3, [1, 63], [0, 1]),
            scan(1..2, [1, 63], [0, 1]),
            scan(0..1, [6, 63], [0, 2]),
            scan(0..1, [1, 63], [2, 1]),
            scan(0..3, [0, 0], [1, 0]),
            scan(2..3, [1, 63], [1, 0]),
            scan(1..2, [1, 63], [1, 0]),
            scan(0..1, [1, 63], [1, 0]),
        ],
    }
}

/// Writes a scan after its Huffman tables, which are the best ones or those of the standard.
pub(crate) fn write(
    picture: &Picture,
    scan: &Scan,
    optimize: bool,
    most_threads: usize,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let parts = parts(picture, scan, most_threads);
    let colour = picture.components.len() > 1;
    let mut tables = HUFFMAN.map(|(counts, symbols)| (counts, symbols.to_vec()));
    let mut used = [true, true, colour, colour];
    if optimize {
        let mut counts = Counts::default();
        for part in for_parts(&parts, |units, counts| code(picture, scan, units, counts))? {
            counts.add(&part);
        }
        used = counts.0.map(|counts| counts.iter().any(|&count| count > 0));
        tables = counts.0.each_ref().map(table);
    }
    for ((index, (counts, symbols)), used) in (0..).zip(&tables).zip(used) {
        if used {
            write_huffman(out, index, counts, symbols);
        }
    }
    let bits = (scan.before << 4) | scan.after;
    write_scan(out, scan.components.clone(), [scan.first, scan.last, bits]);

    let codes: [Codes; 4] = tables.map(|(counts, symbols)| codes(&counts, &symbols));
    let mut coder: Coder<'_> = Coder {
        codes: &codes,
        bits: Bits::new(out),
    };
    if let [all] = &parts[..] {
        code(picture, scan, all.clone(), &mut coder);
        coder.bits.finish();
        return Ok(());
    }
    // A part may start inside a byte: they are put together after.
    let coded = for_parts(&parts, |units, (bytes, rest): &mut (Vec<u8>, _)| {
        let mut coder: Coder<'_, false> = Coder {
            codes: &codes,
            bits: Bits::new(bytes),
        };
        code(picture, scan, units, &mut coder);
        *rest = coder.bits.rest();
    })?;
    for (bytes, (rest, count)) in coded {
        // Whole words: `Bits` writes nothing else before its end.
        for &word in bytes.as_chunks().0 {
            coder.bits.put(u32::from_be_bytes(word), 32);
        }
        coder.bits.put(rest, count);
    }
    coder.bits.finish();
    Ok(())
}

/// The units that threads may take apart: one part if one thread is better.
fn parts(picture: &Picture, scan: &Scan, most_threads: usize) -> Vec<Range<usize>> {
    let (rows, columns) = (picture.bands.len(), picture.columns);
    // The other scans have runs of blocks, which go from a row to the next one.
    let most = if scan.first == 0 { rows } else { 1 };
    let threads = threads(most_threads, rows * columns * 64).min(most);
    let count = if threads > 1 {
        most.min(4 * threads)
    } else {
        1
    };
    let place = |index| rows * index / count * columns;
    (0..count)
        .map(|index| place(index)..place(index + 1))
        .collect()
}

/// Runs `job` on each part, for which it fills a value.
fn for_parts<T: Default + Send>(
    parts: &[Range<usize>],
    job: impl Fn(Range<usize>, &mut T) + Sync,
) -> Result<Vec<T>, Error> {
    let mut out = Vec::new();
    out.resize_with(parts.len(), T::default);
    // `parts` has four parts for each thread.
    let threads = parts.len().div_ceil(4);
    let mut items = parts.iter().zip(&mut out);
    for_each(
        threads,
        || (),
        |()| items.next(),
        |(), (units, out)| {
            job(units.clone(), out);
            Ok(())
        },
    )?;
    Ok(out)
}

/// Gives the symbols of a scan: those of `units` when it has the first coefficients.
fn code(picture: &Picture, scan: &Scan, units: Range<usize>, out: &mut impl Output) {
    let after = u32::from(scan.after);
    if scan.first == 0 {
        // The components one after the other, in units.
        let mut last = [0; 3];
        // The unit before says where the differences start.
        if let Some(before) = units.start.checked_sub(1) {
            picture.visit(before..units.start, |component, block| {
                if let Some(block) = block {
                    last[component] = i32::from(block.values[0]) >> after;
                }
            });
        }
        let whole = scan.last > 0;
        picture.visit(units, |component, block| {
            // The blocks outside the image repeat the one before them, which costs a few bits.
            let value = block.map_or(last[component], |block| i32::from(block.values[0]) >> after);
            let kind = component.min(1);
            let difference = value - last[component];
            if whole {
                block.unwrap_or(&Block::EMPTY).code(difference, kind, out);
            } else if scan.before == 0 {
                out.number(2 * kind, 0, difference);
            } else {
                out.bits(value as u32 & 1, 1);
            }
            last[component] = value;
        });
        return;
    }
    let component = usize::from(scan.components.start);
    let mut run = Run {
        table: 2 * component.min(1) + 1,
        blocks: 0,
        corrections: Vec::new(),
    };
    // The coefficients of the scan.
    let mask = (u64::MAX << scan.first) & (u64::MAX >> (63 - scan.last));
    let blocks = picture.bands.iter().flat_map(|band| &band[component]);
    for block in blocks {
        if scan.before == 0 {
            first_bits(block, block.present & mask, scan, &mut run, out);
        } else {
            next_bit(block, block.present & mask, scan, &mut run, out);
        }
    }
    run.end(out);
}

/// Blocks without anything more to code, which share a symbol (T.81 annex G.1.2.2).
struct Run {
    table: usize,
    blocks: u32,
    /// Their next bits for the coefficients that already have some, and how many.
    corrections: Vec<(u64, u32)>,
}

impl Run {
    /// Adds the end of a block.
    fn add(&mut self, corrections: (u64, u32), out: &mut impl Output) {
        self.blocks += 1;
        if corrections.1 > 0 {
            self.corrections.push(corrections);
        }
        // The most that a symbol can say.
        if self.blocks == 0x7FFF {
            self.end(out);
        }
    }

    #[inline(always)]
    fn end(&mut self, out: &mut impl Output) {
        if self.blocks > 0 {
            let size = self.blocks.ilog2();
            let rest = self.blocks - (1 << size);
            out.symbol(self.table, (size << 4) as usize, rest, size);
            self.blocks = 0;
            for corrections in self.corrections.drain(..) {
                put(corrections, out);
            }
        }
    }
}

/// Writes up to 63 bits.
#[inline(always)]
fn put((bits, count): (u64, u32), out: &mut impl Output) {
    if count > 32 {
        out.bits((bits >> 32) as u32, count - 32);
    }
    out.bits(bits as u32, count.min(32));
}

/// Coefficients of a block for the first time (T.81 figure G.3). `present` tells those of the scan
/// that are not 0.
#[inline(always)]
fn first_bits(block: &Block, present: u64, scan: &Scan, run: &mut Run, out: &mut impl Output) {
    let mut next = usize::from(scan.first);
    let mut left = present;
    while left != 0 {
        let at = left.trailing_zeros() as usize;
        left &= left - 1;
        let value = i32::from(block.values[usize::from(ZIGZAG[at & 63] & 63)]);
        // Towards zero, unlike the first coefficient of blocks.
        let value = value.signum() * (value.abs() >> scan.after);
        if value == 0 {
            continue;
        }
        run.end(out);
        let mut zeros = at - next;
        while zeros >= 16 {
            out.symbol(run.table, 0xF0, 0, 0);
            zeros -= 16;
        }
        out.number(run.table, zeros << 4, value);
        next = at + 1;
    }
    if next <= usize::from(scan.last) {
        run.add((0, 0), out);
    }
}

/// One more bit for the coefficients of a block (T.81 figure G.7).
#[inline(always)]
fn next_bit(block: &Block, present: u64, scan: &Scan, run: &mut Run, out: &mut impl Output) {
    let mut next = usize::from(scan.first);
    // Zeros since the last symbol, and next bits of the other coefficients between them.
    let mut zeros = 0;
    let mut corrections = (0, 0);
    // The end of the block takes the place of the zeros after the last new coefficient.
    let mut fresh = 0u64;
    let mut known = 0u64;
    let mut left = present;
    while left != 0 {
        let at = left.trailing_zeros();
        left &= left - 1;
        let value = block.values[usize::from(ZIGZAG[at as usize & 63] & 63)];
        match value.unsigned_abs() >> scan.after {
            0 => {}
            1 => fresh |= 1 << at,
            _ => known |= 1 << at,
        }
    }
    let mut left = fresh | known;
    while left != 0 {
        let at = left.trailing_zeros() as usize;
        zeros += at - next;
        next = at + 1;
        let new_ones = fresh >> at;
        left &= left - 1;
        while zeros >= 16 && new_ones != 0 {
            run.end(out);
            out.symbol(run.table, 0xF0, 0, 0);
            put(std::mem::take(&mut corrections), out);
            zeros -= 16;
        }
        let value = block.values[usize::from(ZIGZAG[at & 63] & 63)];
        if new_ones & 1 == 0 {
            let bit = value.unsigned_abs() >> scan.after & 1;
            corrections = (corrections.0 << 1 | u64::from(bit), corrections.1 + 1);
            continue;
        }
        run.end(out);
        out.symbol(run.table, zeros << 4 | 1, u32::from(value > 0), 1);
        put(std::mem::take(&mut corrections), out);
        zeros = 0;
    }
    if next <= usize::from(scan.last) || zeros > 0 || corrections.1 > 0 {
        run.add(corrections, out);
    }
}
