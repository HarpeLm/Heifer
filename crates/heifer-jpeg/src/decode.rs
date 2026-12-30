//! Decoding of Huffman-coded JPEG data with 8-bit samples, sequential or progressive, to the samples
//! of each component. [`crate::output`] makes pixels of them.
//!
//! The inverse transform and the chroma upsampling follow the integer arithmetic of the
//! Independent JPEG Group's "islow" and "fancy" algorithms, so that the samples are those of
//! libjpeg-turbo.

use std::borrow::Cow;
use std::ops::Range;

use crate::error::Error;
use crate::frame::{Frame, Layout};
use crate::huffman::{Bits, Code, END_OF_BLOCK, Huffman, extend};
use crate::output::{Colour, write_samples};
use crate::parallel::for_each;
use crate::stream::Reader;
use crate::transform::write_block;

pub use crate::output::ycbcr_to_rgb;
pub use crate::stream::Tables;
pub(crate) use crate::transform::{Square, transpose, transpose_bytes};

/// Natural position of each coefficient in zigzag order.
#[rustfmt::skip]
pub(crate) const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5,
    12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// The coefficients of a block of a progressive picture, in zigzag order.
type Values = [i16; 64];

/// A bit for each coefficient of a block that a scan of the high bits, or the first one of a bit,
/// has set. Apart from the values: most scans have nothing new for most blocks.
type Present = u64;

/// The memory that the coefficients of a block take, in bytes.
pub(crate) const COEFFICIENTS: usize = size_of::<Values>() + size_of::<Present>();

/// The samples of an image, by component.
pub(crate) struct Picture {
    pub(crate) width: usize,
    /// The largest sampling factors.
    pub(crate) factors: (usize, usize),
    pub(crate) components: Vec<Component>,
}

pub(crate) struct Component {
    pub(crate) layout: Layout,
    /// Size in samples, without the padding to whole blocks.
    pub(crate) width: usize,
    pub(crate) height: usize,
    /// Size in blocks, with the padding.
    across: usize,
    down: usize,
    samples: Vec<u8>,
    /// Coefficients of a progressive picture until its last scan, by block.
    values: Vec<Values>,
    present: Vec<Present>,
    /// The quantization table when the first scan of the component starts.
    factors: Option<[u16; 64]>,
    /// The lowest bit received of each coefficient, or `MISSING`.
    received: [u8; 64],
}

const MISSING: u8 = 255;

/// The most scans in a picture of a TIFF file. A small file could otherwise go over a large picture
/// again and again.
const MAX_SCANS: usize = 100;

/// Whole files have a limit on the blocks that all their scans go over instead, since a few hundred
/// scans of a small image are legal and fast. A block takes a few nanoseconds even if a scan has
/// nothing new for it. The usual 10 scans of the largest image that the default options allow stay
/// below `FREE_WORK`.
const FREE_WORK: u64 = 1 << 26;
/// What each byte of the file allows more: 16 times all the blocks, which take a bit each at least.
const WORK_PER_BYTE: u64 = 128;
/// What a scan costs besides its blocks, for its tables.
const SCAN_WORK: u64 = 1 << 13;

/// Decodes a stream of `width` pixels per row into the interleaved components of `out`, with
/// chroma upsampled, and converted from YCbCr to RGB if `rgb`. The stream may have more rows than
/// `out`.
pub fn decode(
    input: &[u8],
    tables: &Tables,
    width: usize,
    channels: usize,
    rgb: bool,
    out: &mut [u8],
) -> Result<(), Error> {
    let rows = out.len() / (width * channels);
    let accept = |frame: &mut Frame| {
        // Encoders round the height of the last strip up to whole blocks at most.
        let heights = rows..=rows.next_multiple_of(32);
        let same = frame.width == width && frame.components.len() == channels;
        let (widest, tallest) = frame.factors();
        let whole_ratios = (frame.components.iter())
            .all(|part| widest % part.horizontal == 0 && tallest % part.vertical == 0);
        if !same || !heights.contains(&frame.height) || !whole_ratios {
            return Err(Error::Corrupt("frame"));
        }
        Ok(())
    };
    let picture = decode_picture(Reader::new(input, false), tables, 1, accept)?;
    let colour = if rgb { Colour::YCbCr } else { Colour::Same };
    write_samples(&picture, colour, 1, out)
}

/// The kinds of frames that are not supported, by marker.
pub(crate) fn unsupported(marker: u8) -> Option<Error> {
    Some(Error::Unsupported(match marker {
        0xC3 => "lossless coding",
        0xC5..=0xC7 | 0xCD..=0xCF | 0xDE => "hierarchical coding",
        0xC9 | 0xCA => "arithmetic coding",
        0xCB => "lossless arithmetic coding",
        0xC8 => "JPEG extensions",
        _ => return None,
    }))
}

/// Decodes the scans of an image, with `threads` threads at most. `accept` checks its size.
pub(crate) fn decode_picture(
    mut reader: Reader<'_>,
    tables: &Tables,
    threads: usize,
    accept: impl Fn(&mut Frame) -> Result<(), Error>,
) -> Result<Picture, Error> {
    let whole = reader.whole;
    let mut tables = Cow::Borrowed(tables);
    let mut picture: Option<Picture> = None;
    let mut progressive = false;
    // Whether the end marker was read, or all that the image can have, after which that marker may
    // be missing.
    let (mut ended, mut complete) = (false, false);
    // The components of the scans so far.
    let mut scanned = 0;
    let mut scans = 0;
    let mut work = FREE_WORK + WORK_PER_BYTE * reader.left() as u64;
    // The data of a scan, kept for the next one.
    let mut clean = Vec::new();
    while let Some(marker) = reader.marker() {
        match marker {
            0xD8 => {}
            0xD9 => {
                ended = true;
                break;
            }
            0xC0..=0xC2 => {
                let segment = reader.segment()?;
                if picture.is_some() {
                    return Err(Error::Corrupt("frame"));
                }
                progressive = marker == 0xC2;
                let mut frame = Frame::parse(segment, progressive, whole)?;
                accept(&mut frame)?;
                picture = Some(Picture::new(&frame));
            }
            0xC3 | 0xC5..=0xCB | 0xCD..=0xCF => {
                return Err(unsupported(marker).unwrap_or(Error::Corrupt("frame")));
            }
            0xDA => {
                let segment = reader.segment()?;
                scans += 1;
                if !whole && scans > MAX_SCANS {
                    return Err(Error::Limits);
                }
                let picture = picture.as_mut().ok_or(Error::Corrupt("scan"))?;
                let mut scan = Scan::new(segment, &tables, &picture.components, whole)?;
                if whole {
                    let cost = SCAN_WORK + scan.blocks(&picture.components);
                    work = work.checked_sub(cost).ok_or(Error::Limits)?;
                }
                scanned += scan.parts.len();
                let decoding = Decoding {
                    reader: &mut reader,
                    clean: &mut clean,
                    interval: tables.restart_interval,
                    threads,
                };
                if progressive {
                    scan.progressive(decoding, &tables, &mut picture.components)?;
                } else {
                    scan.sequential(decoding, &tables, &mut picture.components)?;
                }
                complete = if whole {
                    picture.is_complete()
                } else {
                    !progressive && scanned >= picture.components.len()
                };
                if complete {
                    break;
                }
            }
            0xC4 | 0xDB | 0xDD => tables.to_mut().read(marker, reader.segment()?)?,
            _ => {
                reader.segment()?;
            }
        }
    }
    if whole && !ended && !complete {
        return Err(Error::UnexpectedEof);
    }
    let mut picture = picture.ok_or(Error::Corrupt("frame"))?;
    // What is missing of a progressive picture only makes it less precise.
    if !progressive && !complete {
        return Err(Error::Corrupt("missing component"));
    }
    if progressive {
        drop(clean);
        for component in &mut picture.components {
            component.finish(threads)?;
        }
    }
    Ok(picture)
}

impl Picture {
    fn new(frame: &Frame) -> Self {
        let component = |layout: &Layout| {
            let (width, height) = frame.size(layout);
            let (across, down) = frame.padded(layout);
            let blocks = across * down;
            let coefficients = if frame.progressive { blocks } else { 0 };
            Component {
                layout: *layout,
                width,
                height,
                across,
                down,
                samples: vec![0; blocks * 64],
                values: vec![[0; 64]; coefficients],
                present: vec![0; coefficients],
                factors: None,
                received: [MISSING; 64],
            }
        };
        Self {
            width: frame.width,
            factors: frame.factors(),
            components: frame.components.iter().map(component).collect(),
        }
    }

    /// Whether every bit of every coefficient was received.
    fn is_complete(&self) -> bool {
        (self.components.iter()).all(|component| component.received == [0; 64])
    }
}

/// A component in a scan.
#[derive(Clone)]
struct Selected<'a> {
    component: usize,
    dc: Option<&'a Huffman>,
    ac: Option<&'a Huffman>,
    /// The last average value.
    previous: i32,
    /// For progressive scans: [`Huffman::prefixes`] of the table they use, and the blocks still to
    /// come without a new coefficient.
    prefixes: &'a [u16],
    empty: u32,
}

/// Where a band of a scan stores what it decodes of a component.
#[derive(Default)]
struct Target<'a> {
    horizontal: usize,
    vertical: usize,
    /// Blocks per row.
    across: usize,
    samples: &'a mut [u8],
    values: &'a mut [Values],
    present: &'a mut [Present],
    factors: Option<&'a [u16; 64]>,
}

/// What scans need besides their components.
struct Decoding<'r, 'a> {
    reader: &'r mut Reader<'a>,
    clean: &'r mut Vec<u8>,
    /// Units between restart markers, or 0.
    interval: usize,
    threads: usize,
}

struct Scan<'a, 'b> {
    parts: Vec<Selected<'a>>,
    /// What follows the components in the header.
    parameters: &'b [u8],
}

impl<'a, 'b> Scan<'a, 'b> {
    fn new(
        segment: &'b [u8],
        tables: &'a Tables,
        components: &[Component],
        whole: bool,
    ) -> Result<Self, Error> {
        let (&count, rest) = segment.split_first().ok_or(Error::Corrupt("scan"))?;
        let (selectors, parameters) = rest
            .split_at_checked(2 * usize::from(count))
            .ok_or(Error::Corrupt("scan"))?;
        let mut parts: Vec<Selected<'_>> = Vec::new();
        for selector in selectors.chunks_exact(2) {
            // Some files give the same name to all their components.
            let new = |index| !whole || parts.iter().all(|part| part.component != index);
            let component = (components.iter().enumerate())
                .position(|(index, component)| component.layout.id == selector[0] && new(index))
                .ok_or(Error::Corrupt("scan"))?;
            if whole && selector[1] & 0xCC != 0 {
                return Err(Error::Corrupt("scan"));
            }
            parts.push(Selected {
                component,
                dc: (tables.dc[usize::from(selector[1] >> 4 & 3)].as_ref()).map(Code::table),
                ac: (tables.ac[usize::from(selector[1] & 3)].as_ref()).map(Code::table),
                previous: 0,
                prefixes: &[],
                empty: 0,
            });
        }
        let blocks = |part: &Selected<'_>| {
            let layout = &components[part.component].layout;
            layout.horizontal * layout.vertical
        };
        // T.81 B.2.3 has a limit on the blocks of a unit.
        if parts.is_empty()
            || whole && parts.len() > 1 && parts.iter().map(blocks).sum::<usize>() > 10
        {
            return Err(Error::Corrupt("scan"));
        }
        Ok(Self { parts, parameters })
    }

    /// The number of blocks.
    fn blocks(&self, components: &[Component]) -> u64 {
        let components = self.parts.iter().map(|part| &components[part.component]);
        components
            .map(|component| (component.across * component.down) as u64)
            .sum()
    }

    /// The size of the scan in units: blocks, if a component is alone, or groups of blocks. A
    /// component alone is coded without the blocks that only pad it.
    fn units(&self, components: &[Component]) -> (usize, usize) {
        let first = &components[self.parts[0].component];
        if self.parts.len() == 1 {
            (first.width.div_ceil(8), first.height.div_ceil(8))
        } else {
            let layout = &first.layout;
            (
                first.across / layout.horizontal,
                first.down / layout.vertical,
            )
        }
    }

    fn sequential(
        &mut self,
        decoding: Decoding<'_, '_>,
        tables: &Tables,
        components: &mut [Component],
    ) -> Result<(), Error> {
        for part in &self.parts {
            let component = &mut components[part.component];
            if decoding.reader.whole && component.received[0] != MISSING {
                return Err(Error::Corrupt("repeated scan"));
            }
            component.received = [0; 64];
            component.factors = tables.quantization[component.layout.quantization];
            if part.dc.is_none() || part.ac.is_none() || component.factors.is_none() {
                return Err(Error::Corrupt("missing table"));
            }
        }
        if decoding.threads > 1 && decoding.bands(self.units(components)).is_none() {
            return self.two_steps(decoding, components);
        }
        decoding.run(self, components, |bits, part, target, x, y| {
            let mut block = [[[0; 2]; 8]; 8];
            let last = part.read_block(bits, target, &mut block)?;
            target.write(&block, last, x, y);
            Ok(())
        })
    }

    /// Decodes a sequential scan with several threads. They take turns to read the coefficients of a
    /// few rows, and transform them while another one reads the next ones.
    fn two_steps(
        &self,
        decoding: Decoding<'_, '_>,
        components: &mut [Component],
    ) -> Result<(), Error> {
        let (across, down) = self.units(components);
        let alone = self.parts.len() == 1;
        // The rows that a thread reads at a time.
        let per_row = self.blocks(components) as usize / down;
        let rows = BATCH.div_ceil(per_row);
        let mut targets: Vec<_> = (components.iter_mut())
            .map(|component| component.bands(rows, alone))
            .collect();
        let mut walk = Walk::new(
            decoding.reader,
            decoding.clean,
            decoding.interval,
            &self.parts,
        );
        let mut starts = (0..down).step_by(rows);
        let next = |batch: &mut Vec<ReadBlock>| {
            let rows = rows.min(down - starts.next()?);
            let mut targets: Vec<_> = (targets.iter_mut())
                .map(|bands| bands.next().unwrap_or_default())
                .collect();
            batch.clear();
            batch.reserve_exact(rows * per_row);
            let read = walk.rows(across, rows, &mut targets, |bits, part, target, x, y| {
                let mut block = [[[0; 2]; 8]; 8];
                let last = part.read_block(bits, target, &mut block)?;
                batch.push(ReadBlock {
                    block,
                    last,
                    component: part.component,
                    x,
                    y,
                });
                Ok(())
            });
            Some(read.map(|()| targets))
        };
        for_each(decoding.threads, Vec::new, next, |batch, targets| {
            let mut targets = targets?;
            for read in batch {
                targets[read.component].write(&read.block, read.last, read.x, read.y);
            }
            Ok(())
        })
    }

    /// Decodes some of the coefficients, or one more bit of them.
    fn progressive(
        &mut self,
        decoding: Decoding<'_, '_>,
        tables: &Tables,
        components: &mut [Component],
    ) -> Result<(), Error> {
        let &[start, end, position, ..] = self.parameters else {
            return Err(Error::Corrupt("scan"));
        };
        let (start, end) = (usize::from(start), usize::from(end));
        let (high, low) = (position >> 4, position & 15);
        // The average values have scans of their own; the other coefficients are never interleaved.
        let band = if start == 0 {
            end == 0
        } else {
            start <= end && end < 64 && self.parts.len() == 1
        };
        if !band || low > 13 {
            return Err(Error::Corrupt("scan"));
        }
        for part in &mut self.parts {
            let component = &mut components[part.component];
            for received in &mut component.received[start..=end] {
                // First the high bits, then the other ones, one at a time.
                let expected = if high == 0 { MISSING } else { low + 1 };
                let valid = *received == expected && (high == 0 || high == low + 1);
                if decoding.reader.whole && !valid {
                    return Err(Error::Corrupt("order of the scans"));
                }
                *received = low;
            }
            if component.factors.is_none() {
                component.factors = tables.quantization[component.layout.quantization];
            }
            part.prefixes = match if start == 0 { part.dc } else { part.ac } {
                Some(table) => table.prefixes(),
                // One more bit of the averages needs no code.
                None if start == 0 && high != 0 => &[],
                None => return Err(Error::Corrupt("missing table")),
            };
        }
        if start > 0 {
            let decode = if high == 0 { first_bits } else { next_bit };
            let band = u64::MAX >> (63 - (end - start)) << start;
            return decoding.run(self, components, |bits, part, target, x, y| {
                let index = y * target.across + x;
                let present = &mut target.present[index];
                // Nothing new, for most blocks of most scans.
                if part.empty > 0 && (high == 0 || *present & band == 0) {
                    part.empty -= 1;
                    return Ok(());
                }
                let table = part.ac.ok_or(Error::Corrupt("missing table"))?;
                let block = (&mut target.values[index], present);
                let empty = &mut part.empty;
                decode(
                    bits,
                    table,
                    part.prefixes,
                    empty,
                    block,
                    start..end + 1,
                    low,
                )
            });
        }
        if high != 0 {
            return decoding.run(self, components, |bits, _, target, x, y| {
                target.values[y * target.across + x][0] |= (bits.take(1) << low) as i16;
                Ok(())
            });
        }
        decoding.run(self, components, |bits, part, target, x, y| {
            let table = part.dc.ok_or(Error::Corrupt("missing table"))?;
            let size = u32::from(bits.symbol(table, part.prefixes)?);
            if size > 11 {
                return Err(Error::Corrupt("coefficients"));
            }
            let value = extend(bits.take(size), size);
            part.previous = part.previous.wrapping_add(value);
            target.values[y * target.across + x][0] = (part.previous << low) as i16;
            Ok(())
        })
    }
}

/// The blocks that a thread reads at a time, at least.
const BATCH: usize = 1024;

/// The most memory that a thread takes for the coefficients it reads, if a row of units has
/// `blocks` blocks.
pub(crate) fn batch(blocks: usize) -> usize {
    (BATCH + blocks) * size_of::<ReadBlock>()
}

/// The coefficients of a block, and where its samples go.
struct ReadBlock {
    block: Square,
    /// The zigzag index of the last one.
    last: usize,
    component: usize,
    x: usize,
    y: usize,
}

impl Selected<'_> {
    /// Reads the coefficients of a sequential block, and gives the zigzag index of the last one.
    #[inline(always)]
    fn read_block(
        &mut self,
        bits: &mut Bits<'_>,
        target: &Target<'_>,
        block: &mut Square,
    ) -> Result<usize, Error> {
        let (Some(dc), Some(ac), Some(factors)) = (self.dc, self.ac, target.factors) else {
            return Err(Error::Corrupt("missing table"));
        };
        read_block(bits, dc, ac, factors, &mut self.previous, block)
    }
}

impl Target<'_> {
    /// Writes the samples of the block in column `x` and row `y`. `last` is the zigzag index of its
    /// last coefficient.
    #[inline(always)]
    fn write(&mut self, block: &Square, last: usize, x: usize, y: usize) {
        let stride = self.across * 8;
        write_block(
            block,
            last,
            &mut self.samples[(y * stride + x) * 8..],
            stride,
        );
    }
}

impl Decoding<'_, '_> {
    /// Calls `block` on every block of a scan, in the order of the stream, with its column and row
    /// in its target.
    #[inline(always)]
    fn run(
        self,
        scan: &Scan<'_, '_>,
        components: &mut [Component],
        block: impl Fn(
            &mut Bits<'_>,
            &mut Selected<'_>,
            &mut Target<'_>,
            usize,
            usize,
        ) -> Result<(), Error>
        + Sync,
    ) -> Result<(), Error> {
        let (across, down) = scan.units(components);
        let alone = scan.parts.len() == 1;
        let Some((rows, intervals)) = self.bands((across, down)) else {
            let mut targets: Vec<_> = (components.iter_mut())
                .map(|component| component.bands(down, alone).next().unwrap_or_default())
                .collect();
            let mut walk = Walk::new(self.reader, self.clean, self.interval, &scan.parts);
            return walk.rows(across, down, &mut targets, &block);
        };

        // The threads have their own.
        *self.clean = Vec::new();
        // Where each band starts. After a missing marker, all of them do there, and fail.
        let count = down.div_ceil(rows);
        let mut starts = vec![self.reader.position];
        for index in 1..(across * down).div_ceil(self.interval) {
            self.reader.skip_coefficients();
            if index % intervals == 0 {
                starts.push(self.reader.position);
            }
            if self.reader.restart_marker(index - 1).is_err() {
                starts.resize(count, self.reader.position);
                break;
            }
        }
        self.reader.skip_coefficients();
        let mut targets: Vec<_> = (components.iter_mut())
            .map(|component| component.bands(rows, alone))
            .collect();
        let ends = starts.iter().copied().skip(1).chain([self.reader.position]);
        let mut bands = starts.iter().zip(ends).enumerate();
        let next = |_: &mut _| {
            let (index, (&start, end)) = bands.next()?;
            let targets: Vec<_> = (targets.iter_mut())
                .map(|bands| bands.next().unwrap_or_default())
                .collect();
            Some((index, start..end, targets))
        };
        let state = || (self.reader.clone(), Vec::new());
        for_each(
            self.threads,
            state,
            next,
            |(reader, clean), (index, range, mut targets)| {
                reader.position = range.start;
                clean.clear();
                clean.reserve_exact(range.len());
                let mut walk =
                    Walk::after(reader, clean, self.interval, &scan.parts, index * intervals);
                walk.rows(across, rows.min(down - index * rows), &mut targets, &block)
            },
        )
    }

    /// How to share a scan between threads: the rows of units in each band, and their restart
    /// intervals. They only start at the start of a row, so that each band has samples of its own.
    fn bands(&self, (across, down): (usize, usize)) -> Option<(usize, usize)> {
        if self.threads < 2 || self.interval == 0 {
            return None;
        }
        let rows = if across % self.interval == 0 {
            1
        } else if self.interval % across == 0 {
            self.interval / across
        } else {
            return None;
        };
        // At most 256 bands.
        let rows = rows * down.div_ceil(rows).div_ceil(256);
        (rows < down).then_some((rows, rows * across / self.interval))
    }
}

/// The state of a thread that reads the units of a scan.
struct Walk<'r, 'a> {
    reader: &'r mut Reader<'a>,
    /// The data up to the next marker.
    clean: &'r mut Vec<u8>,
    /// The state of [`Bits`], without its data.
    bits: Bits<'static>,
    parts: Vec<Selected<'r>>,
    /// Units between restart markers, or 0.
    interval: usize,
    until_restart: usize,
    /// The intervals that ended with a marker.
    ended: usize,
}

impl<'r, 'a> Walk<'r, 'a> {
    fn new(
        reader: &'r mut Reader<'a>,
        clean: &'r mut Vec<u8>,
        interval: usize,
        parts: &[Selected<'r>],
    ) -> Self {
        clean.clear();
        clean.reserve_exact(reader.left());
        reader.coefficients(clean);
        Self {
            reader,
            clean,
            bits: Bits::new(&[]),
            parts: parts.to_vec(),
            interval,
            until_restart: interval,
            ended: 0,
        }
    }

    /// Starts after `before` restart intervals. If there are any, at the marker that ends them.
    fn after(
        reader: &'r mut Reader<'a>,
        clean: &'r mut Vec<u8>,
        interval: usize,
        parts: &[Selected<'r>],
        before: usize,
    ) -> Self {
        if before == 0 {
            return Self::new(reader, clean, interval, parts);
        }
        Self {
            reader,
            clean,
            bits: Bits::new(&[]),
            parts: parts.to_vec(),
            interval,
            until_restart: 0,
            ended: before - 1,
        }
    }

    /// Calls `block` on every block of the next rows of units.
    // Not inlined, so that more of its values stay in registers.
    #[inline(never)]
    fn rows(
        &mut self,
        across: usize,
        rows: usize,
        targets: &mut [Target<'_>],
        mut block: impl FnMut(
            &mut Bits<'_>,
            &mut Selected<'_>,
            &mut Target<'_>,
            usize,
            usize,
        ) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let alone = self.parts.len() == 1;
        let mut bits = self.bits.with(self.clean);
        for y in 0..rows {
            for x in 0..across {
                if self.interval > 0 {
                    if self.until_restart == 0 {
                        if bits.overrun() {
                            return Err(self.reader.missing());
                        }
                        self.reader.restart_marker(self.ended)?;
                        self.ended += 1;
                        self.reader.coefficients(self.clean);
                        bits = Bits::new(self.clean);
                        for part in &mut self.parts {
                            (part.previous, part.empty) = (0, 0);
                        }
                        self.until_restart = self.interval;
                    }
                    self.until_restart -= 1;
                }
                for part in &mut self.parts {
                    let target = &mut targets[part.component];
                    let (horizontal, vertical) = if alone {
                        (1, 1)
                    } else {
                        (target.horizontal, target.vertical)
                    };
                    for block_y in y * vertical..(y + 1) * vertical {
                        for block_x in x * horizontal..(x + 1) * horizontal {
                            if let Err(error) = block(&mut bits, part, target, block_x, block_y) {
                                // The bits made up after the end of a file may give any error.
                                return Err(match self.reader.missing() {
                                    Error::UnexpectedEof if bits.missing > 0 => {
                                        Error::UnexpectedEof
                                    }
                                    _ => error,
                                });
                            }
                        }
                    }
                }
            }
            if bits.overrun() {
                return Err(self.reader.missing());
            }
        }
        self.bits = bits.with(&[]);
        Ok(())
    }
}

/// Reads the high bits of a band of coefficients. `empty` counts the next blocks that have none.
fn first_bits(
    bits: &mut Bits<'_>,
    table: &Huffman,
    prefixes: &[u16],
    empty: &mut u32,
    (values, present): (&mut Values, &mut Present),
    band: Range<usize>,
    low: u8,
) -> Result<(), Error> {
    let mut index = band.start;
    while index < band.end {
        let symbol = bits.symbol(table, prefixes)?;
        let (run, size) = (u32::from(symbol >> 4), u32::from(symbol & 15));
        if size == 0 && run < 15 {
            *empty = (1 << run) - 1 + bits.take(run);
            break;
        }
        index += run as usize;
        if size != 0 {
            if index >= band.end {
                return Err(Error::Corrupt("coefficients"));
            }
            values[index & 63] = (extend(bits.take(size), size) << low) as i16;
            *present |= 1 << index;
        }
        index += 1;
    }
    Ok(())
}

/// Reads one more bit of a band of coefficients: of those that are not zero, and the first one of
/// some others.
fn next_bit(
    bits: &mut Bits<'_>,
    table: &Huffman,
    prefixes: &[u16],
    empty: &mut u32,
    (values, present): (&mut Values, &mut Present),
    band: Range<usize>,
    low: u8,
) -> Result<(), Error> {
    let one = 1i16 << low;
    // The coefficients of the band that are still to come.
    let mut left = (u64::MAX >> (64 - band.len())) << band.start;
    // Reads a bit for each of some coefficients that are not zero.
    let refine = |bits: &mut Bits<'_>, values: &mut Values, mut present: Present| {
        while present != 0 {
            // Their bits, 16 at a time.
            let count = present.count_ones().min(16);
            let mut next = bits.take(count) << (32 - count);
            for _ in 0..count {
                let value = &mut values[present.trailing_zeros() as usize & 63];
                if next >> 31 != 0 && *value & one == 0 {
                    *value = value.wrapping_add(if *value < 0 { -one } else { one });
                }
                next <<= 1;
                present &= present - 1;
            }
        }
    };
    if *empty == 0 {
        while left != 0 {
            let symbol = bits.symbol(table, prefixes)?;
            let run = u32::from(symbol >> 4);
            let new = match symbol & 15 {
                0 if run < 15 => {
                    *empty = (1 << run) + bits.take(run);
                    break;
                }
                0 => 0,
                1 if bits.take(1) != 0 => one,
                1 => -one,
                _ => return Err(Error::Corrupt("coefficients")),
            };
            // Skip `run` zeros, and refine what is between them.
            let mut zeros = left & !*present;
            for _ in 0..run {
                zeros &= zeros.wrapping_sub(1);
            }
            // The next zero, and what comes before it: all that is left if there is none.
            let zero = zeros & zeros.wrapping_neg();
            let before = left & zero.wrapping_sub(1);
            refine(bits, values, before & *present);
            left &= !(before | zero);
            if zero != 0 && new != 0 {
                values[zero.trailing_zeros() as usize & 63] = new;
                *present |= zero;
            }
        }
    }
    if *empty > 0 {
        *empty -= 1;
        refine(bits, values, left & *present);
    }
    Ok(())
}

/// Reads the coefficients of a block, and gives the zigzag index of the last one.
#[inline(always)]
fn read_block(
    shared: &mut Bits<'_>,
    dc: &Huffman,
    ac: &Huffman,
    quantization: &[u16; 64],
    previous: &mut i32,
    block: &mut Square,
) -> Result<usize, Error> {
    let mut bits = *shared;
    bits.refill();
    let (distance, value) = bits.coefficient(dc)?;
    // Without a run of zeros before it; a difference of 0 reads as the end of a block.
    if distance != 1 && distance != END_OF_BLOCK {
        return Err(Error::Corrupt("coefficients"));
    }
    *previous = previous.wrapping_add(value);
    let block = block.as_flattened_mut();
    // Damaged streams may leave the 16-bit range: like libjpeg, they wrap around.
    let scaled =
        |value: i32, factor: u16| (value.wrapping_mul(i32::from(factor)) as i16).to_le_bytes();
    block[0] = scaled(*previous, quantization[0]);
    let mut last = 0;
    while last < 63 {
        bits.refill();
        let (distance, value) = bits.coefficient(ac)?;
        let index = last + distance;
        let (Some(&position), Some(&factor)) = (ZIGZAG.get(index), quantization.get(index)) else {
            if index >= END_OF_BLOCK {
                break;
            }
            return Err(Error::Corrupt("coefficients"));
        };
        block[usize::from(position & 63)] = scaled(value, factor);
        last = index;
    }
    *shared = bits;
    Ok(last)
}

impl Component {
    /// Splits the component into bands of `rows` rows of units. A unit is a block if the component
    /// is `alone` in its scan.
    fn bands(&mut self, rows: usize, alone: bool) -> impl Iterator<Item = Target<'_>> {
        let layout = self.layout;
        let rows = if alone { rows } else { rows * layout.vertical };
        let blocks = rows * self.across;
        let mut values = self.values.chunks_mut(blocks);
        let mut present = self.present.chunks_mut(blocks);
        let (across, factors) = (self.across, self.factors.as_ref());
        self.samples
            .chunks_mut(blocks * 64)
            .map(move |samples| Target {
                horizontal: layout.horizontal,
                vertical: layout.vertical,
                across,
                samples,
                values: values.next().unwrap_or_default(),
                present: present.next().unwrap_or_default(),
                factors,
            })
    }

    /// Makes the samples of a progressive picture, after its last scan.
    fn finish(&mut self, threads: usize) -> Result<(), Error> {
        let factors = self.factors.ok_or(Error::Corrupt("missing component"))?;
        let across = self.across;
        let values = std::mem::take(&mut self.values);
        let present = std::mem::take(&mut self.present);
        let coefficients = values.chunks(across).zip(present.chunks(across));
        let mut rows = coefficients.zip(self.samples.chunks_mut(across * 64));
        for_each(
            threads,
            || (),
            |()| rows.next(),
            |(), ((values, present), samples)| {
                for (x, (values, &present)) in values.iter().zip(present).enumerate() {
                    let mut block = [[[0; 2]; 8]; 8];
                    let last = scale(values, present, &factors, &mut block);
                    write_block(&block, last, &mut samples[x * 8..], across * 8);
                }
                Ok(())
            },
        )
    }

    pub(crate) fn row(&self, y: usize) -> &[u8] {
        &self.samples[y * self.across * 8..][..self.width]
    }
}

/// Writes the coefficients times `factors`, and gives the zigzag index of the last one.
#[inline(always)]
fn scale(values: &Values, present: Present, factors: &[u16; 64], block: &mut Square) -> usize {
    let block = block.as_flattened_mut();
    // Most of them are 0.
    let mut present = present | 1;
    let last = 63 - present.leading_zeros() as usize;
    while present != 0 {
        let index = present.trailing_zeros() as usize & 63;
        let scaled = values[index].wrapping_mul(factors[index] as i16);
        block[usize::from(ZIGZAG[index] & 63)] = scaled.to_le_bytes();
        present &= present - 1;
    }
    last
}
