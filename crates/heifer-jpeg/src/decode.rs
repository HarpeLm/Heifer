//! Decoding of Huffman-coded JPEG data with 8-bit samples, sequential or progressive.
//!
//! The inverse transform and the chroma upsampling follow the integer arithmetic of the
//! Independent JPEG Group's "islow" and "fancy" algorithms, so that the samples are those of
//! libjpeg-turbo.

use std::borrow::Cow;
use std::num::Wrapping;
use std::ops::Range;

use crate::error::Error;

/// Natural position of each coefficient in zigzag order.
#[rustfmt::skip]
pub(crate) const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5,
    12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const LOOKUP_BITS: u32 = 12;

/// How far a coefficient is from the one before it when it ends the block instead.
const END_OF_BLOCK: usize = 128;
/// Flag of the lookup entries that need more work.
const PARTIAL: i32 = 1 << 7;

/// A Huffman code. For the next 10 bits, `lookup` holds a whole coefficient if they are enough: the
/// bits to consume in bits 0..6, the distance from the coefficient before it in bits 8..16 and its
/// value in bits 16..32. With `PARTIAL`, bits 8..16 are only the symbol, and there are no bits to
/// consume if the code is longer.
#[derive(Clone)]
struct Huffman {
    lookup: [i32; 1 << LOOKUP_BITS],
    /// First code of each length above the last one, shifted to 16 bits.
    limits: [u32; 18],
    /// Index in `symbols` of the first code of each length, less that code.
    offsets: [i32; 17],
    symbols: [u8; 256],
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
    fn new(counts: &[u8; 16], values: &[u8]) -> Result<Self, Error> {
        let mut table = Self {
            lookup: [PARTIAL; 1 << LOOKUP_BITS],
            limits: [0; 18],
            offsets: [0; 17],
            symbols: [0; 256],
        };
        table
            .symbols
            .get_mut(..values.len())
            .ok_or(Error::Corrupt("Huffman table"))?
            .copy_from_slice(values);
        let (mut code, mut index) = (0u32, 0u32);
        for (length, &count) in (1u32..).zip(counts) {
            table.offsets[length as usize] = index as i32 - code as i32;
            for _ in 0..count {
                if code >> length != 0 {
                    return Err(Error::Corrupt("Huffman table"));
                }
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
        Ok(table)
    }

    /// For the next `LOOKUP_BITS` bits, the symbol of the code they start with in bits 8..16 and
    /// its length, or 0 if it is longer. Progressive scans have a use of their own for the bits
    /// after the symbol, which `lookup` has already read.
    fn codes(&self) -> Vec<u16> {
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
fn extend(bits: u32, size: u32) -> i32 {
    let value = bits as i32;
    // Half of the range, or 0 for a size of 0.
    if value < 1 << size >> 1 {
        value - (1 << size) + 1
    } else {
        value
    }
}

/// The tables of a stream. A TIFF file may store them once, in its `JPEGTables` tag.
#[derive(Clone, Default)]
pub struct Tables {
    /// In zigzag order.
    quantization: [Option<[u16; 64]>; 4],
    dc: [Option<Box<Huffman>>; 4],
    ac: [Option<Box<Huffman>>; 4],
    restart_interval: usize,
}

impl Tables {
    /// Reads a stream that only has tables, such as the content of a `JPEGTables` tag.
    pub fn parse(data: &[u8]) -> Result<Self, Error> {
        let mut tables = Self::default();
        let mut reader = Reader { data, position: 0 };
        while let Some(marker) = reader.marker() {
            match marker {
                0xD8 => {}
                0xD9 => break,
                _ => {
                    let segment = reader.segment()?;
                    tables.read(marker, segment)?;
                }
            }
        }
        Ok(tables)
    }

    /// Reads a table segment, and ignores the other ones.
    fn read(&mut self, marker: u8, mut data: &[u8]) -> Result<(), Error> {
        match marker {
            0xDB => {
                while let [kind, rest @ ..] = data {
                    let wide = kind >> 4 != 0;
                    let size = if wide { 128 } else { 64 };
                    let values = rest.get(..size).ok_or(Error::Corrupt("tables"))?;
                    let mut table = [0u16; 64];
                    for (index, value) in table.iter_mut().enumerate() {
                        *value = if wide {
                            u16::from_be_bytes([values[2 * index], values[2 * index + 1]])
                        } else {
                            u16::from(values[index])
                        };
                    }
                    *self
                        .quantization
                        .get_mut(usize::from(kind & 15))
                        .ok_or(Error::Corrupt("tables"))? = Some(table);
                    data = &rest[size..];
                }
            }
            0xC4 => {
                while let [kind, rest @ ..] = data {
                    let (counts, rest) = rest
                        .split_first_chunk::<16>()
                        .ok_or(Error::Corrupt("tables"))?;
                    let total = counts.iter().map(|&count| usize::from(count)).sum();
                    let values = rest.get(..total).ok_or(Error::Corrupt("tables"))?;
                    let tables = if kind >> 4 == 0 {
                        &mut self.dc
                    } else {
                        &mut self.ac
                    };
                    *tables
                        .get_mut(usize::from(kind & 15))
                        .ok_or(Error::Corrupt("tables"))? =
                        Some(Box::new(Huffman::new(counts, values)?));
                    data = &rest[total..];
                }
            }
            0xDD => {
                let interval = data.first_chunk::<2>().ok_or(Error::Corrupt("tables"))?;
                self.restart_interval = usize::from(u16::from_be_bytes(*interval));
            }
            _ => {}
        }
        Ok(())
    }
}

struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    /// The next marker, skipping whatever comes before it.
    fn marker(&mut self) -> Option<u8> {
        loop {
            let rest = self.data.get(self.position..)?;
            let start = rest.iter().position(|&byte| byte == 0xFF)?;
            let code = *rest.get(start + 1)?;
            self.position += start + 1;
            // 0xFF may repeat; 0 and the restart markers belong to the coefficients.
            if !matches!(code, 0xFF | 0 | 0xD0..=0xD7) {
                self.position += 1;
                return Some(code);
            }
        }
    }

    /// Copies to `clean` the coefficients at the current position, without the zero stuffed after
    /// each 0xFF, and moves to the marker that ends them.
    fn coefficients(&mut self, clean: &mut Vec<u8>) {
        clean.clear();
        let mut rest = self.data.get(self.position..).unwrap_or_default();
        while let Some(&byte) = rest.first() {
            if let Some(bytes) = rest.first_chunk::<8>() {
                let word = u64::from_le_bytes(*bytes);
                // No byte is 0xFF: no byte of the complement is zero.
                if (!word).wrapping_sub(0x0101_0101_0101_0101) & word & 0x8080_8080_8080_8080 == 0 {
                    clean.extend_from_slice(bytes);
                    rest = &rest[8..];
                    continue;
                }
            }
            let taken = match rest {
                [0xFF, 0, ..] => 2,
                [0xFF, ..] => break,
                _ => 1,
            };
            clean.push(byte);
            rest = &rest[taken..];
        }
        self.position = self.data.len() - rest.len();
    }

    /// Moves after a restart marker.
    fn restart_marker(&mut self) -> Result<(), Error> {
        let rest = self.data.get(self.position..).unwrap_or_default();
        // 0xFF may repeat before the code of the marker.
        let code = rest.iter().position(|&byte| byte != 0xFF);
        let code = code.ok_or(Error::Corrupt("restart marker"))?;
        if !matches!(rest[code], 0xD0..=0xD7) {
            return Err(Error::Corrupt("restart marker"));
        }
        self.position += code + 1;
        Ok(())
    }

    fn segment(&mut self) -> Result<&'a [u8], Error> {
        let rest = self.data.get(self.position..).ok_or(Error::UnexpectedEof)?;
        let length = rest.first_chunk::<2>().ok_or(Error::UnexpectedEof)?;
        let length = usize::from(u16::from_be_bytes(*length));
        let segment = rest.get(2..length).ok_or(Error::UnexpectedEof)?;
        self.position += length;
        Ok(segment)
    }
}

/// The coefficients of a block of a progressive picture, in zigzag order.
#[derive(Clone)]
struct Coefficients {
    values: [i16; 64],
    /// A bit for each one that a scan of the high bits, or the first one of a bit, has set.
    present: u64,
}

struct Component {
    id: u8,
    /// Sampling factors.
    horizontal: usize,
    vertical: usize,
    quantization: usize,
    /// Size in samples, without the padding to whole blocks.
    width: usize,
    height: usize,
    /// Samples per row of `samples`.
    stride: usize,
    samples: Vec<u8>,
    /// Coefficients of a progressive picture until its last scan, by block.
    coefficients: Vec<Coefficients>,
    /// The quantization table when the first scan of the component starts, for the same.
    factors: Option<[u16; 64]>,
}

/// The most scans in a picture. A small file could otherwise go over a large one again and again.
const MAX_SCANS: usize = 100;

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
    let mut reader = Reader {
        data: input,
        position: 0,
    };
    let mut tables = Cow::Borrowed(tables);
    let mut components: Vec<Component> = Vec::new();
    let mut progressive = false;
    let mut scanned = 0;
    let mut scans = 0;
    while let Some(marker) = reader.marker() {
        match marker {
            0xD8 => {}
            0xD9 => break,
            0xC0..=0xC2 => {
                let segment = reader.segment()?;
                if !components.is_empty() {
                    return Err(Error::Corrupt("frame"));
                }
                progressive = marker == 0xC2;
                components = read_frame(segment, width, rows, channels, progressive)?;
            }
            // Lossless and arithmetic-coded frames.
            0xC3 | 0xC5..=0xCB | 0xCD..=0xCF => {
                return Err(Error::Unsupported("lossless or arithmetic coding"));
            }
            0xDA => {
                let segment = reader.segment()?;
                scans += 1;
                if scans > MAX_SCANS {
                    return Err(Error::Limits);
                }
                if progressive {
                    progressive_scan(&mut reader, segment, &tables, &mut components)?;
                    continue;
                }
                scanned += scan(&mut reader, segment, &tables, &mut components)?;
                if scanned >= channels {
                    break;
                }
            }
            0xC4 | 0xDB | 0xDD => tables.to_mut().read(marker, reader.segment()?)?,
            _ => {
                reader.segment()?;
            }
        }
    }
    if progressive {
        for component in &mut components {
            component.finish()?;
        }
    } else if scanned < channels {
        return Err(Error::Corrupt("frame"));
    }
    interleave(&components, width, rgb, out);
    Ok(())
}

fn read_frame(
    segment: &[u8],
    width: usize,
    rows: usize,
    channels: usize,
    progressive: bool,
) -> Result<Vec<Component>, Error> {
    let [precision, h1, h0, w1, w0, count, rest @ ..] = segment else {
        return Err(Error::Corrupt("frame"));
    };
    if *precision != 8 {
        return Err(Error::UnsupportedPrecision(*precision));
    }
    let frame_height = usize::from(u16::from_be_bytes([*h1, *h0]));
    let frame_width = usize::from(u16::from_be_bytes([*w1, *w0]));
    // Encoders round the height of the last strip up to whole blocks at most.
    if frame_width != width
        || frame_height < rows
        || frame_height > rows.next_multiple_of(32)
        || usize::from(*count) != channels
        || rest.len() != 3 * channels
    {
        return Err(Error::Corrupt("frame"));
    }
    let factors = |component: &[u8]| {
        (
            usize::from(component[1] >> 4),
            usize::from(component[1] & 15),
        )
    };
    let (mut widest, mut tallest) = (1, 1);
    for component in rest.chunks_exact(3) {
        let (horizontal, vertical) = factors(component);
        if !(1..=4).contains(&horizontal) || !(1..=4).contains(&vertical) {
            return Err(Error::Corrupt("frame"));
        }
        widest = widest.max(horizontal);
        tallest = tallest.max(vertical);
    }
    let across = frame_width.div_ceil(8 * widest);
    let down = frame_height.div_ceil(8 * tallest);
    rest.chunks_exact(3)
        .map(|component| {
            let (horizontal, vertical) = factors(component);
            if widest % horizontal != 0 || tallest % vertical != 0 {
                return Err(Error::Corrupt("frame"));
            }
            let stride = across * horizontal * 8;
            let blocks = across * horizontal * down * vertical;
            Ok(Component {
                id: component[0],
                horizontal,
                vertical,
                quantization: usize::from(component[2] & 3),
                width: (frame_width * horizontal).div_ceil(widest),
                height: (frame_height * vertical).div_ceil(tallest),
                stride,
                samples: vec![0; blocks * 64],
                coefficients: vec![
                    Coefficients {
                        values: [0; 64],
                        present: 0,
                    };
                    if progressive { blocks } else { 0 }
                ],
                factors: None,
            })
        })
        .collect()
}

/// A component in a scan.
struct Selected<'a> {
    component: usize,
    dc: Option<&'a Huffman>,
    ac: Option<&'a Huffman>,
    /// The last average value.
    previous: i32,
    /// For progressive scans: what [`Huffman::codes`] gives for the table they use, and the blocks
    /// still to come without a new coefficient.
    codes: Vec<u16>,
    empty: u32,
}

/// Reads the components of a scan, and gives the parameters that follow them.
fn read_scan<'a, 'b>(
    segment: &'b [u8],
    tables: &'a Tables,
    components: &[Component],
) -> Result<(Vec<Selected<'a>>, &'b [u8]), Error> {
    let (&count, rest) = segment.split_first().ok_or(Error::Corrupt("scan"))?;
    let (selectors, rest) = rest
        .split_at_checked(2 * usize::from(count))
        .ok_or(Error::Corrupt("scan"))?;
    let mut parts = Vec::new();
    for selector in selectors.chunks_exact(2) {
        let component = components
            .iter()
            .position(|component| component.id == selector[0])
            .ok_or(Error::Corrupt("scan"))?;
        parts.push(Selected {
            component,
            dc: tables.dc[usize::from(selector[1] >> 4 & 3)].as_deref(),
            ac: tables.ac[usize::from(selector[1] & 3)].as_deref(),
            previous: 0,
            codes: Vec::new(),
            empty: 0,
        });
    }
    if parts.is_empty() {
        return Err(Error::Corrupt("scan"));
    }
    Ok((parts, rest))
}

/// Calls `block` on every block of a scan, in the order of the stream, with its column and row.
#[inline(always)]
fn walk(
    reader: &mut Reader<'_>,
    restart_interval: usize,
    parts: &mut [Selected<'_>],
    components: &mut [Component],
    mut block: impl FnMut(
        &mut Bits<'_>,
        &mut Selected<'_>,
        &mut Component,
        usize,
        usize,
    ) -> Result<(), Error>,
) -> Result<(), Error> {
    let first = &components[parts[0].component];
    // A component alone is coded without the blocks that only pad it.
    let alone = parts.len() == 1;
    let (across, down) = if alone {
        (first.width.div_ceil(8), first.height.div_ceil(8))
    } else {
        (
            first.stride / (8 * first.horizontal),
            first.samples.len() / first.stride / (8 * first.vertical),
        )
    };

    let mut data = Vec::new();
    reader.coefficients(&mut data);
    let mut bits = Bits::new(&data);
    let mut until_restart = restart_interval;
    for y in 0..down {
        for x in 0..across {
            if restart_interval > 0 {
                if until_restart == 0 {
                    if bits.overrun() {
                        return Err(Error::Corrupt("scan"));
                    }
                    reader.restart_marker()?;
                    reader.coefficients(&mut data);
                    bits = Bits::new(&data);
                    for part in &mut *parts {
                        (part.previous, part.empty) = (0, 0);
                    }
                    until_restart = restart_interval;
                }
                until_restart -= 1;
            }
            for part in &mut *parts {
                let component = &mut components[part.component];
                let (horizontal, vertical) = if alone {
                    (1, 1)
                } else {
                    (component.horizontal, component.vertical)
                };
                for block_y in y * vertical..(y + 1) * vertical {
                    for block_x in x * horizontal..(x + 1) * horizontal {
                        block(&mut bits, part, component, block_x, block_y)?;
                    }
                }
            }
        }
        if bits.overrun() {
            return Err(Error::Corrupt("scan"));
        }
    }
    Ok(())
}

/// Decodes a sequential scan, and gives the number of components it holds.
// Not inlined, so that more of its values stay in registers.
#[inline(never)]
fn scan(
    reader: &mut Reader<'_>,
    segment: &[u8],
    tables: &Tables,
    components: &mut [Component],
) -> Result<usize, Error> {
    let (mut parts, _) = read_scan(segment, tables, components)?;
    for part in &parts {
        let component = &mut components[part.component];
        component.factors = tables.quantization[component.quantization];
        if part.dc.is_none() || part.ac.is_none() || component.factors.is_none() {
            return Err(Error::Corrupt("scan"));
        }
    }
    let interval = tables.restart_interval;
    walk(
        reader,
        interval,
        &mut parts,
        components,
        |bits, part, component, x, y| {
            let (Some(dc), Some(ac), Some(factors)) = (part.dc, part.ac, &component.factors) else {
                return Err(Error::Corrupt("scan"));
            };
            let mut block = [[[0; 2]; 8]; 8];
            let last = read_block(bits, dc, ac, factors, &mut part.previous, &mut block)?;
            component.write_block(&block, last, x, y);
            Ok(())
        },
    )?;
    Ok(parts.len())
}

/// Decodes a progressive scan: some of the coefficients, or one more bit of them.
// Not inlined, so that more of its values stay in registers.
#[inline(never)]
fn progressive_scan(
    reader: &mut Reader<'_>,
    segment: &[u8],
    tables: &Tables,
    components: &mut [Component],
) -> Result<(), Error> {
    let (mut parts, parameters) = read_scan(segment, tables, components)?;
    let &[start, end, position, ..] = parameters else {
        return Err(Error::Corrupt("scan"));
    };
    let (start, end) = (usize::from(start), usize::from(end));
    let (high, low) = (position >> 4, position & 15);
    // The average values have scans of their own; the other coefficients are never interleaved.
    let band = if start == 0 {
        end == 0
    } else {
        start <= end && end < 64 && parts.len() == 1
    };
    if !band || low > 13 {
        return Err(Error::Corrupt("scan"));
    }
    for part in &mut parts {
        let component = &mut components[part.component];
        if component.factors.is_none() {
            component.factors = tables.quantization[component.quantization];
        }
        part.codes = match if start == 0 { part.dc } else { part.ac } {
            Some(table) => table.codes(),
            // One more bit of the averages needs no code.
            None if start == 0 && high != 0 => Vec::new(),
            None => return Err(Error::Corrupt("scan")),
        };
    }
    let interval = tables.restart_interval;
    walk(
        reader,
        interval,
        &mut parts,
        components,
        |bits, part, component, x, y| {
            let block = &mut component.coefficients[y * (component.stride / 8) + x];
            let table = if start == 0 { part.dc } else { part.ac };
            if start > 0 {
                let table = table.ok_or(Error::Corrupt("coefficients"))?;
                let decode = if high == 0 { first_bits } else { next_bit };
                let band = start..end + 1;
                return decode(bits, table, &part.codes, &mut part.empty, block, band, low);
            }
            if high != 0 {
                block.values[0] |= (bits.take(1) << low) as i16;
                return Ok(());
            }
            let table = table.ok_or(Error::Corrupt("coefficients"))?;
            let size = u32::from(bits.symbol(table, &part.codes)?);
            if size > 11 {
                return Err(Error::Corrupt("coefficients"));
            }
            let value = extend(bits.take(size), size);
            part.previous = part.previous.wrapping_add(value);
            block.values[0] = (part.previous << low) as i16;
            Ok(())
        },
    )
}

/// Reads the high bits of a band of coefficients. `empty` counts the blocks that have none.
fn first_bits(
    bits: &mut Bits<'_>,
    table: &Huffman,
    codes: &[u16],
    empty: &mut u32,
    block: &mut Coefficients,
    band: Range<usize>,
    low: u8,
) -> Result<(), Error> {
    if *empty > 0 {
        *empty -= 1;
        return Ok(());
    }
    let mut index = band.start;
    while index < band.end {
        let symbol = bits.symbol(table, codes)?;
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
            block.values[index & 63] = (extend(bits.take(size), size) << low) as i16;
            block.present |= 1 << index;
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
    codes: &[u16],
    empty: &mut u32,
    block: &mut Coefficients,
    band: Range<usize>,
    low: u8,
) -> Result<(), Error> {
    let one = 1i16 << low;
    // The coefficients of the band that are still to come.
    let mut left = (u64::MAX >> (64 - band.len())) << band.start;
    // Reads a bit for each of some coefficients that are not zero.
    let refine = |bits: &mut Bits<'_>, values: &mut [i16; 64], mut present: u64| {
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
            let symbol = bits.symbol(table, codes)?;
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
            let mut zeros = left & !block.present;
            for _ in 0..run {
                zeros &= zeros.wrapping_sub(1);
            }
            // The next zero, and what comes before it: all that is left if there is none.
            let zero = zeros & zeros.wrapping_neg();
            let before = left & zero.wrapping_sub(1);
            refine(bits, &mut block.values, before & block.present);
            left &= !(before | zero);
            if zero != 0 && new != 0 {
                block.values[zero.trailing_zeros() as usize & 63] = new;
                block.present |= zero;
            }
        }
    }
    if *empty > 0 {
        *empty -= 1;
        refine(bits, &mut block.values, left & block.present);
    }
    Ok(())
}

/// Reads the coefficients of a block, and gives the zigzag index of the last one.
#[inline]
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

/// MSB-first bits of the coefficients, up to the next marker. After that it gives zeros, and
/// counts them.
#[derive(Clone, Copy)]
struct Bits<'a> {
    /// The data without the zero stuffed after each 0xFF.
    data: &'a [u8],
    position: usize,
    /// The next bits, from the highest one down.
    buffer: u64,
    count: u32,
    /// Bytes made up after the end of the data.
    missing: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            position: 0,
            buffer: 0,
            count: 0,
            missing: 0,
        }
    }

    /// Whether more bits were consumed than the data has.
    fn overrun(&self) -> bool {
        self.missing * 8 > self.count as usize
    }

    /// Makes at least 56 bits available.
    #[inline(always)]
    fn refill(&mut self) {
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
    fn coefficient(&mut self, table: &Huffman) -> Result<(usize, i32), Error> {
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

    /// Reads the symbol of a code. `codes` comes from [`Huffman::codes`].
    #[inline(always)]
    fn symbol(&mut self, table: &Huffman, codes: &[u16]) -> Result<u8, Error> {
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
    fn take(&mut self, size: u32) -> u32 {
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

/// Rows of coefficients, or of values between the two passes: 16 bits are enough for every valid
/// stream. Damaged ones may overflow, so everything wraps. In little-endian bytes, so that
/// `transpose` moves four values at once.
pub(crate) type Square = [[[u8; 2]; 8]; 8];

/// One pass of the inverse transform on the columns, rounded and shifted right by `SHIFT`. With
/// `LOW`, the rows from 4 on are zero.
///
/// A single loop with everything in its body is what the compiler vectorizes.
#[inline(always)]
fn pass<const SHIFT: u32, const LOW: bool>(input: &Square, output: &mut Square) {
    const fn w(value: i32) -> Wrapping<i32> {
        Wrapping(value)
    }
    for x in 0..8 {
        let row = |y: usize| {
            if LOW && y >= 4 {
                w(0)
            } else {
                w(i32::from(i16::from_le_bytes(input[y][x])))
            }
        };
        // Constants of the Loeffler-Ligtenberg-Moschytz algorithm, times 2^13.
        let (i0, i2, i4, i6) = (row(0), row(2), row(4), row(6));
        let z = (i2 + i6) * w(4433);
        let t2 = z - i6 * w(15137);
        let t3 = z + i2 * w(6270);
        let t0 = (i0 + i4) * w(1 << 13);
        let t1 = (i0 - i4) * w(1 << 13);
        let even = [t0 + t3, t1 + t2, t1 - t2, t0 - t3];

        let (i1, i3, i5, i7) = (row(1), row(3), row(5), row(7));
        let z5 = (i7 + i3 + i5 + i1) * w(9633);
        let z1 = (i7 + i1) * w(-7373);
        let z2 = (i5 + i3) * w(-20995);
        let z3 = (i7 + i3) * w(-16069) + z5;
        let z4 = (i5 + i1) * w(-3196) + z5;
        let odd = [
            i1 * w(12299) + z1 + z4,
            i3 * w(25172) + z2 + z3,
            i5 * w(16819) + z2 + z4,
            i7 * w(2446) + z1 + z3,
        ];
        let round = |value: Wrapping<i32>| ((value + w(1 << (SHIFT - 1))).0 >> SHIFT) as i16;
        output[0][x] = round(even[0] + odd[0]).to_le_bytes();
        output[1][x] = round(even[1] + odd[1]).to_le_bytes();
        output[2][x] = round(even[2] + odd[2]).to_le_bytes();
        output[3][x] = round(even[3] + odd[3]).to_le_bytes();
        output[4][x] = round(even[3] - odd[3]).to_le_bytes();
        output[5][x] = round(even[2] - odd[2]).to_le_bytes();
        output[6][x] = round(even[1] - odd[1]).to_le_bytes();
        output[7][x] = round(even[0] - odd[0]).to_le_bytes();
    }
}

/// Transposes the first `COLUMNS` columns, 4 values at a time.
#[inline(always)]
pub(crate) fn transpose<const COLUMNS: usize>(input: &Square, output: &mut Square) {
    const EVEN: u64 = 0x0000_FFFF_0000_FFFF;
    for top in [0, 4] {
        for left in (0..COLUMNS).step_by(4) {
            let load = |y: usize| {
                let mut bytes = [0; 8];
                bytes.copy_from_slice(input[top + y][left..left + 4].as_flattened());
                u64::from_le_bytes(bytes)
            };
            let (a, b, c, d) = (load(0), load(1), load(2), load(3));
            let (ab, cd) = (a & EVEN | (b & EVEN) << 16, c & EVEN | (d & EVEN) << 16);
            let (ab_odd, cd_odd) = (a >> 16 & EVEN | b & !EVEN, c >> 16 & EVEN | d & !EVEN);
            let rows = [
                ab & 0xFFFF_FFFF | cd << 32,
                ab_odd & 0xFFFF_FFFF | cd_odd << 32,
                ab >> 32 | cd >> 32 << 32,
                ab_odd >> 32 | cd_odd >> 32 << 32,
            ];
            for (y, bits) in rows.into_iter().enumerate() {
                let row = output[left + y][top..top + 4].as_flattened_mut();
                row.copy_from_slice(&bits.to_le_bytes());
            }
        }
    }
}

/// Transposes 8 rows of 8 bytes. Without a loop, which link-time optimization would keep as one.
#[inline(always)]
pub(crate) fn transpose_bytes([a, b, c, d, e, f, g, h]: [u64; 8]) -> [u64; 8] {
    /// Exchanges the high parts of `a` with the low parts of `b`.
    #[inline(always)]
    fn exchange(a: u64, b: u64, bits: u32, low: u64) -> (u64, u64) {
        (a & low | (b & low) << bits, a >> bits & low | b & !low)
    }
    let wide = |a, b| exchange(a, b, 32, 0x0000_0000_FFFF_FFFF);
    let ((a, e), (b, f), (c, g), (d, h)) = (wide(a, e), wide(b, f), wide(c, g), wide(d, h));
    let pairs = |a, b| exchange(a, b, 16, 0x0000_FFFF_0000_FFFF);
    let ((a, c), (b, d), (e, g), (f, h)) = (pairs(a, c), pairs(b, d), pairs(e, g), pairs(f, h));
    let bytes = |a, b| exchange(a, b, 8, 0x00FF_00FF_00FF_00FF);
    let ((a, b), (c, d), (e, f), (g, h)) = (bytes(a, b), bytes(c, d), bytes(e, f), bytes(g, h));
    [a, b, c, d, e, f, g, h]
}

/// Writes the inverse transform of `block` at the start of `target`. `last` is the zigzag index of
/// its last coefficient.
fn transform(block: &Square, last: usize, target: &mut [u8], stride: usize) {
    let mut columns = [[[0; 2]; 8]; 8];
    let mut turned = columns;
    let mut values = columns;
    if last < 10 {
        // The first ten coefficients are in the first four rows and columns.
        pass::<11, true>(block, &mut columns);
        transpose::<4>(&columns, &mut turned);
        pass::<18, true>(&turned, &mut values);
    } else {
        pass::<11, false>(block, &mut columns);
        transpose::<8>(&columns, &mut turned);
        pass::<18, false>(&turned, &mut values);
    }
    let mut samples = [0; 64];
    for (sample, &value) in samples.iter_mut().zip(values.as_flattened()) {
        *sample = clamp(i16::from_le_bytes(value));
    }
    let mut rows = [0; 8];
    for (row, samples) in rows.iter_mut().zip(samples.as_chunks::<8>().0) {
        *row = u64::from_le_bytes(*samples);
    }
    for (target, row) in target.chunks_mut(stride).zip(transpose_bytes(rows)) {
        target[..8].copy_from_slice(&row.to_le_bytes());
    }
}

#[inline(always)]
fn clamp(value: i16) -> u8 {
    value.wrapping_add(128).clamp(0, 255) as u8
}

/// Brings every component to full size and interleaves them.
fn interleave(components: &[Component], width: usize, rgb: bool, out: &mut [u8]) {
    let channels = components.len();
    let widest = components.iter().map(|c| c.horizontal).max().unwrap_or(1);
    let tallest = components.iter().map(|c| c.vertical).max().unwrap_or(1);
    let mut upsampled = vec![vec![0u8; width.next_multiple_of(PART) + 1]; channels];
    let mut line = Vec::new();
    for (y, row) in out.chunks_exact_mut(width * channels).enumerate() {
        for (component, target) in components.iter().zip(&mut upsampled) {
            let ratio = (widest / component.horizontal, tallest / component.vertical);
            component.upsample(y, ratio, width, target, &mut line);
        }
        match upsampled.as_slice() {
            [only] => row.copy_from_slice(&only[..width]),
            [a, b, c] => {
                let samples = a
                    .as_chunks()
                    .0
                    .iter()
                    .zip(b.as_chunks().0)
                    .zip(c.as_chunks().0);
                for (pixels, ((a, b), c)) in row.chunks_mut(3 * PART).zip(samples) {
                    let convert = if rgb {
                        ycbcr_part_to_rgb
                    } else {
                        interleave_part
                    };
                    let pixels = pixels.as_chunks_mut::<3>().0;
                    if let Some(pixels) = pixels.first_chunk_mut() {
                        convert(a, b, c, pixels);
                    } else {
                        let mut converted = [[0; 3]; PART];
                        convert(a, b, c, &mut converted);
                        pixels.copy_from_slice(&converted[..pixels.len()]);
                    }
                }
            }
            all => {
                for (channel, samples) in all.iter().enumerate() {
                    let targets = row[channel..].iter_mut().step_by(channels);
                    for (target, &sample) in targets.zip(samples) {
                        *target = sample;
                    }
                }
            }
        }
    }
}

/// Pixels converted together, enough for the compiler to vectorize.
const PART: usize = 64;

type Part = [u8; PART];

fn interleave_part(a: &Part, b: &Part, c: &Part, out: &mut [[u8; 3]; PART]) {
    for index in 0..PART {
        out[index] = [a[index], b[index], c[index]];
    }
}

/// Converts the planes first: interleaved in the same loop, they would be stored byte by byte.
fn ycbcr_part_to_rgb(y: &Part, cb: &Part, cr: &Part, out: &mut [[u8; 3]; PART]) {
    let (mut red, mut green, mut blue) = ([0; PART], [0; PART], [0; PART]);
    for index in 0..PART {
        [red[index], green[index], blue[index]] = ycbcr_to_rgb(y[index], cb[index], cr[index]);
    }
    for index in 0..PART {
        out[index] = [red[index], green[index], blue[index]];
    }
}

/// The conversion of JPEG, with the rounding of the IJG code.
#[inline(always)]
pub fn ycbcr_to_rgb(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let y = i16::from(y);
    let cb = i16::from(cb) - 128;
    let cr = i16::from(cr) - 128;
    // The coefficients 1.402, -0.34414, -0.71414 and 1.772 times 2^16, less a whole number that is
    // added apart: what is left fits 16 bits, which vectorizes better.
    let scale = |sum: i32| ((sum + 32768) >> 16) as i16;
    let (cb32, cr32) = (i32::from(cb), i32::from(cr));
    [
        y + cr + scale(26345 * cr32),
        y - cr + scale(18734 * cr32 - 22554 * cb32),
        y + 2 * cb + scale(-14942 * cb32),
    ]
    .map(|value| value.clamp(0, 255) as u8)
}

impl Component {
    /// Writes the samples of the block in column `x` and row `y`. `last` is the zigzag index of its
    /// last coefficient.
    #[inline(always)]
    fn write_block(&mut self, block: &Square, last: usize, x: usize, y: usize) {
        let target = &mut self.samples[(y * self.stride + x) * 8..];
        if last == 0 {
            // Only the average: what the transform gives for it.
            let average = i32::from(i16::from_le_bytes(block[0][0]));
            let value = clamp(((average + 4) >> 3) as i16);
            for row in target.chunks_mut(self.stride).take(8) {
                row[..8].fill(value);
            }
        } else {
            transform(block, last, target, self.stride);
        }
    }

    /// Makes the samples of a progressive picture, after its last scan.
    fn finish(&mut self) -> Result<(), Error> {
        let factors = self.factors.ok_or(Error::Corrupt("coefficients"))?;
        let across = self.stride / 8;
        for (index, coefficients) in std::mem::take(&mut self.coefficients).iter().enumerate() {
            let mut block = [[[0; 2]; 8]; 8];
            let values = block.as_flattened_mut();
            // Most of them are 0.
            let mut present = coefficients.present | 1;
            let last = 63 - present.leading_zeros() as usize;
            while present != 0 {
                let index = present.trailing_zeros() as usize & 63;
                let scaled = coefficients.values[index].wrapping_mul(factors[index] as i16);
                values[usize::from(ZIGZAG[index] & 63)] = scaled.to_le_bytes();
                present &= present - 1;
            }
            self.write_block(&block, last, index % across, index / across);
        }
        Ok(())
    }

    fn row(&self, y: usize) -> &[u8] {
        &self.samples[y * self.stride..][..self.width]
    }

    /// Writes row `y` of the picture. Halved components are interpolated, with 3/4 of the nearest
    /// sample and 1/4 of the next one in each direction. `line` is a buffer.
    fn upsample(
        &self,
        y: usize,
        ratio: (usize, usize),
        width: usize,
        target: &mut [u8],
        line: &mut Vec<u16>,
    ) {
        let near = self.row(y / ratio.1);
        let next = if y % 2 == 0 {
            (y / 2).saturating_sub(1)
        } else {
            (y / 2 + 1).min(self.height - 1)
        };
        // The IJG code repeats samples instead when there are two or fewer.
        match ratio {
            (1, 1) => target[..width].copy_from_slice(near),
            (1, 2) => {
                let round = 1 + y as i32 % 2;
                for ((target, &a), &b) in target.iter_mut().zip(near).zip(self.row(next)) {
                    *target = ((3 * i32::from(a) + i32::from(b) + round) >> 2) as u8;
                }
            }
            (2, 1) if self.width > 2 => {
                line.clear();
                line.push(u16::from(near[0]));
                line.extend(near.iter().map(|&sample| u16::from(sample)));
                widen::<2>(line, target, 1, 2);
            }
            (2, 2) if self.width > 2 => {
                line.clear();
                line.push(0);
                let pairs = near.iter().zip(self.row(next));
                line.extend(pairs.map(|(&a, &b)| 3 * u16::from(a) + u16::from(b)));
                line[0] = line[1];
                widen::<4>(line, target, 8, 7);
            }
            _ => {
                for (part, &sample) in target[..width].chunks_mut(ratio.0).zip(near) {
                    part.fill(sample);
                }
            }
        }
    }
}

/// Writes two samples for each value of `line` but the first, which repeats the second.
fn widen<const SHIFT: u32>(line: &mut Vec<u16>, target: &mut [u8], left: u16, right: u16) {
    line.push(line[line.len() - 1]);
    let values = line.iter().zip(&line[1..]).zip(&line[2..]);
    for (pair, ((&before, &value), &after)) in target.as_chunks_mut::<2>().0.iter_mut().zip(values)
    {
        *pair = [
            ((3 * value + before + left) >> SHIFT) as u8,
            ((3 * value + after + right) >> SHIFT) as u8,
        ];
    }
}
