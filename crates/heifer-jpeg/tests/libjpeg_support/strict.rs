//! A slow reader of JPEG files, written from T.81 alone. It shares nothing with the crate, and
//! refuses whatever the standard forbids, even what decoders accept. From the coefficients, it
//! computes the samples with the formula of the inverse transform, in floating point.

use std::f64::consts::PI;

/// Position in a block, row by row, of each coefficient in zigzag order (figure A.6).
pub fn zigzag() -> [usize; 64] {
    let mut order: Vec<usize> = (0..64).collect();
    // Along each diagonal, up or down by turns.
    order.sort_by_key(|at| {
        let (row, column) = (at / 8, at % 8);
        let sum = row + column;
        (sum, if sum % 2 == 0 { column } else { row })
    });
    order.try_into().unwrap()
}

#[derive(Debug, Clone)]
pub struct Component {
    pub id: u8,
    pub h: usize,
    pub v: usize,
    pub table: usize,
    /// Size in samples (A.1.1).
    pub width: usize,
    pub height: usize,
    /// Size in blocks, with those that complete the last MCUs.
    pub across: usize,
    pub down: usize,
    /// Quantized, in zigzag order.
    pub blocks: Vec<[i32; 64]>,
    /// The quantization table in zigzag order, once a scan used it.
    pub quantization: Option<[u16; 64]>,
    /// Bits still missing in each coefficient, or `None` before its first scan.
    pub missing: [Option<u8>; 64],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    pub components: Vec<usize>,
    pub start: usize,
    pub end: usize,
    pub high: u8,
    pub low: u8,
    /// Bytes of its coefficients.
    pub size: usize,
}

#[derive(Debug, Clone)]
pub struct File {
    /// 0xC0 to 0xC2.
    pub frame: u8,
    pub width: usize,
    pub height: usize,
    pub components: Vec<Component>,
    /// The application and comment segments, in order, without marker and length.
    pub segments: Vec<(u8, Vec<u8>)>,
    pub scans: Vec<Scan>,
    /// Every marker but the restart ones.
    pub markers: Vec<u8>,
    pub restart: usize,
}

fn ensure(condition: bool, problem: impl Into<String>) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(problem.into())
    }
}

/// A Huffman table: for each code its length, its bits and its symbol (annex C).
#[derive(Clone)]
struct Codes(Vec<(u32, u32, u8)>);

impl Codes {
    fn new(counts: &[u8], symbols: &[u8]) -> Result<Self, String> {
        let mut codes = Vec::new();
        let mut code = 0u32;
        let mut symbols_left = symbols.iter();
        for (length, &count) in (1..).zip(counts) {
            for _ in 0..count {
                // C.2: the code of ones only is the start of longer ones, never a code. It also
                // keeps the codes within their length.
                ensure(
                    code < (1 << length) - 1,
                    format!("a code of {length} bits is all ones or too many"),
                )?;
                codes.push((length, code, *symbols_left.next().unwrap()));
                code += 1;
            }
            code <<= 1;
        }
        let mut sorted = symbols.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        ensure(sorted.len() == symbols.len(), "a symbol has two codes")?;
        Ok(Self(codes))
    }
}

/// The bits of a restart interval, without the stuffed zeros.
struct Bits {
    data: Vec<u8>,
    at: usize,
}

impl Bits {
    fn bit(&mut self) -> Result<u32, String> {
        let byte = self.data.get(self.at / 8).ok_or("the data end too early")?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Ok(bit.into())
    }

    /// RECEIVE of figure F.17.
    fn receive(&mut self, count: u32) -> Result<u32, String> {
        (0..count).try_fold(0, |value, _| Ok(value << 1 | self.bit()?))
    }

    /// EXTEND of figure F.12.
    fn signed(&mut self, count: u32) -> Result<i32, String> {
        let value = self.receive(count)? as i32;
        let negative = count > 0 && value < 1 << (count - 1);
        Ok(if negative {
            value - (1 << count) + 1
        } else {
            value
        })
    }

    /// DECODE of figure F.16.
    fn symbol(&mut self, codes: &Codes) -> Result<u8, String> {
        let (mut code, mut length) = (0, 0);
        // In the order of their length.
        for &(other_length, other, symbol) in &codes.0 {
            while length < other_length {
                code = code << 1 | self.bit()?;
                length += 1;
            }
            if code == other {
                return Ok(symbol);
            }
        }
        Err("bits that are no code".into())
    }

    /// F.1.2.3: ones fill the last byte, and nothing follows.
    fn finish(mut self) -> Result<(), String> {
        let left = self.data.len() * 8 - self.at;
        ensure(left < 8, format!("{left} bits after the last block"))?;
        for _ in 0..left {
            ensure(self.bit()? == 1, "the last byte is not filled with ones")?;
        }
        Ok(())
    }
}

fn word(data: &[u8], at: usize) -> Result<usize, String> {
    let bytes = data.get(at..at + 2).ok_or("the file ends too early")?;
    Ok(usize::from(bytes[0]) << 8 | usize::from(bytes[1]))
}

struct Reader {
    file: File,
    quantization: [Option<[u16; 64]>; 4],
    /// DC then AC.
    codes: [[Option<Codes>; 4]; 2],
    /// Whether 16-bit quantization tables are accepted: libjpeg writes them for 8-bit samples,
    /// which B.2.4.1 forbids.
    wide_tables: bool,
}

/// Reads a file that must follow every rule, and hold every bit of every coefficient.
pub fn read(data: &[u8]) -> Result<File, String> {
    let file = read_partial(data, false)?;
    for component in &file.components {
        ensure(
            component.missing == [Some(0); 64],
            format!("component {} is not complete", component.id),
        )?;
    }
    Ok(file)
}

/// Like [`read`] for files of other encoders: they may lack coefficients of a progressive picture,
/// and have the 16-bit quantization tables that libjpeg writes, if `wide_tables`.
pub fn read_partial(data: &[u8], wide_tables: bool) -> Result<File, String> {
    ensure(data.starts_with(&[0xFF, 0xD8]), "no SOI")?;
    let mut reader = Reader {
        file: File {
            frame: 0,
            width: 0,
            height: 0,
            components: Vec::new(),
            segments: Vec::new(),
            scans: Vec::new(),
            markers: vec![0xD8],
            restart: 0,
        },
        quantization: [None; 4],
        codes: Default::default(),
        wide_tables,
    };
    let mut at = 2;
    loop {
        let marker = word(data, at)?;
        ensure(marker > 0xFF00, format!("no marker at byte {at}"))?;
        let marker = marker as u8;
        reader.file.markers.push(marker);
        at += 2;
        if marker == 0xD9 {
            ensure(!reader.file.scans.is_empty(), "no scan")?;
            ensure(at == data.len(), "data after EOI")?;
            break;
        }
        let length = word(data, at)?;
        ensure(length >= 2, "a segment shorter than its length")?;
        let segment = (data.get(at + 2..at + length)).ok_or("a segment goes past the end")?;
        at += length;
        match marker {
            0xC0..=0xC2 => reader.frame(marker, segment)?,
            0xC4 => reader.huffman(segment)?,
            0xDB => reader.quantization(segment)?,
            0xDD => {
                ensure(segment.len() == 2, "length of DRI")?;
                reader.file.restart = word(segment, 0)?;
            }
            0xDA => at = reader.scan(segment, data, at)?,
            0xE0..=0xEF | 0xFE => reader.file.segments.push((marker, segment.to_vec())),
            _ => return Err(format!("marker {marker:02X}")),
        }
    }
    reader.applications()?;
    Ok(reader.file)
}

impl Reader {
    fn frame(&mut self, marker: u8, segment: &[u8]) -> Result<(), String> {
        let file = &mut self.file;
        ensure(file.frame == 0, "two frames")?;
        file.frame = marker;
        ensure(segment.len() >= 6, "length of SOF")?;
        ensure(segment[0] == 8, "precision")?;
        (file.height, file.width) = (word(segment, 1)?, word(segment, 3)?);
        ensure(file.width > 0 && file.height > 0, "size of 0")?;
        let count = usize::from(segment[5]);
        ensure((1..=4).contains(&count), "number of components")?;
        ensure(segment.len() == 6 + 3 * count, "length of SOF")?;
        for data in segment[6..].chunks(3) {
            let (h, v) = (usize::from(data[1] >> 4), usize::from(data[1] & 15));
            ensure(
                (1..=4).contains(&h) && (1..=4).contains(&v),
                "sampling factors",
            )?;
            ensure(data[2] < 4, "number of a quantization table")?;
            ensure(
                file.components.iter().all(|other| other.id != data[0]),
                "two components with one identifier",
            )?;
            file.components.push(Component {
                id: data[0],
                h,
                v,
                table: data[2].into(),
                width: 0,
                height: 0,
                across: 0,
                down: 0,
                blocks: Vec::new(),
                quantization: None,
                missing: [None; 64],
            });
        }
        let h_max = file.components.iter().map(|c| c.h).max().unwrap();
        let v_max = file.components.iter().map(|c| c.v).max().unwrap();
        for component in &mut file.components {
            component.width = (file.width * component.h).div_ceil(h_max);
            component.height = (file.height * component.v).div_ceil(v_max);
            component.across = file.width.div_ceil(8 * h_max) * component.h;
            component.down = file.height.div_ceil(8 * v_max) * component.v;
            component.blocks = vec![[0; 64]; component.across * component.down];
        }
        Ok(())
    }

    fn quantization(&mut self, mut segment: &[u8]) -> Result<(), String> {
        ensure(!segment.is_empty(), "an empty DQT")?;
        while let [first, rest @ ..] = segment {
            let (wide, table) = (first >> 4, usize::from(first & 15));
            ensure(wide <= u8::from(self.wide_tables), "precision of a DQT")?;
            ensure(table < 4, "number of a DQT")?;
            let size = 64 * (usize::from(wide) + 1);
            ensure(rest.len() >= size, "length of DQT")?;
            let mut values = [0; 64];
            for (index, value) in values.iter_mut().enumerate() {
                *value = if wide == 0 {
                    rest[index].into()
                } else {
                    word(rest, 2 * index)? as u16
                };
            }
            ensure(!values.contains(&0), "a quantization of 0")?;
            self.quantization[table] = Some(values);
            segment = &rest[size..];
        }
        Ok(())
    }

    fn huffman(&mut self, mut segment: &[u8]) -> Result<(), String> {
        ensure(!segment.is_empty(), "an empty DHT")?;
        while let [first, rest @ ..] = segment {
            let (class, table) = (usize::from(first >> 4), usize::from(first & 15));
            ensure(class < 2, "class of a DHT")?;
            ensure(table < 4, "number of a DHT")?;
            let counts = rest.get(..16).ok_or("length of DHT")?;
            let total: usize = counts.iter().map(|&count| usize::from(count)).sum();
            ensure((1..=256).contains(&total), "number of codes")?;
            let symbols = rest.get(16..16 + total).ok_or("length of DHT")?;
            if class == 0 {
                // Table F.1.
                ensure(symbols.iter().all(|&size| size <= 11), "a DC symbol")?;
            }
            self.codes[class][table] = Some(Codes::new(counts, symbols)?);
            segment = &rest[16 + total..];
        }
        Ok(())
    }

    /// Reads a scan whose data start at `at`, and gives where they end.
    fn scan(&mut self, header: &[u8], data: &[u8], mut at: usize) -> Result<usize, String> {
        ensure(self.file.frame != 0, "a scan before the frame")?;
        let count = usize::from(*header.first().ok_or("length of SOS")?);
        ensure((1..=4).contains(&count), "number of components of a scan")?;
        ensure(header.len() == 4 + 2 * count, "length of SOS")?;
        let mut scan = Scan {
            components: Vec::new(),
            start: header[1 + 2 * count].into(),
            end: header[2 + 2 * count].into(),
            high: header[3 + 2 * count] >> 4,
            low: header[3 + 2 * count] & 15,
            size: 0,
        };
        let mut tables = Vec::new();
        for selector in header[1..=2 * count].chunks(2) {
            let index = (self.file.components.iter())
                .position(|component| component.id == selector[0])
                .ok_or("a scan of an unknown component")?;
            // B.2.3: in the order of the frame, each once.
            ensure(
                scan.components.last().is_none_or(|&last| last < index),
                "order of the components of a scan",
            )?;
            scan.components.push(index);
            tables.push((usize::from(selector[1] >> 4), usize::from(selector[1] & 15)));
        }
        self.check_script(&scan)?;
        let progressive = self.file.frame == 0xC2;
        let mut codes = Vec::new();
        for &(dc, ac) in &tables {
            let most = if self.file.frame == 0xC0 { 2 } else { 4 };
            ensure(dc < most && ac < most, "number of a Huffman table")?;
            // Refinements of DC have no code, and a scan has only DC or only AC if progressive.
            let get = |class: usize, table: usize, used: bool| {
                let codes = self.codes[class][table].clone();
                ensure(!used || codes.is_some(), "a missing Huffman table")?;
                Ok::<_, String>(codes.unwrap_or(Codes(Vec::new())))
            };
            codes.push((
                get(0, dc, scan.start == 0 && scan.high == 0)?,
                get(1, ac, scan.end > 0)?,
            ));
        }
        for &index in &scan.components {
            let component = &mut self.file.components[index];
            let table = self.quantization[component.table].ok_or("a missing quantization table")?;
            // B.2.4.1: a table may change between the scans, but not for a component that has begun.
            ensure(
                component.quantization.is_none_or(|before| before == table),
                "a quantization table changes between the scans of a component",
            )?;
            component.quantization = Some(table);
        }

        // The units of the scan: MCUs, or the blocks of the only component (A.2).
        let components = &mut self.file.components;
        let (across, down) = if let [index] = scan.components[..] {
            let component = &components[index];
            (component.width.div_ceil(8), component.height.div_ceil(8))
        } else {
            let blocks: usize = (scan.components.iter())
                .map(|&index| components[index].h * components[index].v)
                .sum();
            ensure(blocks <= 10, "more than 10 blocks in an MCU")?;
            let first = &components[scan.components[0]];
            (first.across / first.h, first.down / first.v)
        };
        let units = across * down;
        let interval = if self.file.restart == 0 {
            units
        } else {
            self.file.restart
        };
        let begin = at;
        for (number, first) in (0..units).step_by(interval).enumerate() {
            if number > 0 {
                let expected = 0xFFD0 + (number - 1) % 8;
                ensure(word(data, at)? == expected, "a wrong restart marker")?;
                at += 2;
            }
            let mut bits = Bits {
                data: Vec::new(),
                at: 0,
            };
            loop {
                let byte = *data.get(at).ok_or("the file ends in a scan")?;
                if byte == 0xFF {
                    if data.get(at + 1) != Some(&0) {
                        break;
                    }
                    at += 1;
                }
                bits.data.push(byte);
                at += 1;
            }
            let mut last = [0; 4];
            let mut run = 0;
            for unit in first..units.min(first + interval) {
                let (x, y) = (unit % across, unit / across);
                for (part, &index) in scan.components.iter().enumerate() {
                    let component = &mut components[index];
                    let (h, v) = if scan.components.len() == 1 {
                        (1, 1)
                    } else {
                        (component.h, component.v)
                    };
                    for block in 0..h * v {
                        let (column, row) = (x * h + block % h, y * v + block / h);
                        let block = &mut component.blocks[row * component.across + column];
                        let codes = &codes[part];
                        if !progressive {
                            sequential(&mut bits, codes, &mut last[part], block)
                        } else if scan.end == 0 {
                            dc(&mut bits, &codes.0, &scan, &mut last[part], block)
                        } else if scan.high == 0 {
                            ac_first(&mut bits, &codes.1, &scan, &mut run, block)
                        } else {
                            ac_next(&mut bits, &codes.1, &scan, &mut run, block)
                        }
                        .map_err(|problem| {
                            let scan = self.file.scans.len();
                            format!(
                                "scan {scan}, component {index}, block ({column}, {row}): {problem}"
                            )
                        })?;
                    }
                }
            }
            ensure(run == 0, "a run of empty blocks goes past the end")?;
            bits.finish()?;
        }
        scan.size = at - begin;
        self.file.scans.push(scan);
        Ok(at)
    }

    /// Table B.3 and G.1.1.1.
    fn check_script(&mut self, scan: &Scan) -> Result<(), String> {
        let &Scan {
            start,
            end,
            high,
            low,
            ..
        } = scan;
        if self.file.frame != 0xC2 {
            ensure(
                (start, end, high, low) == (0, 63, 0, 0),
                "band of a sequential scan",
            )?;
        } else {
            ensure(start <= end && end <= 63, "band of a scan")?;
            ensure(start > 0 || end == 0, "a scan with DC and AC")?;
            ensure(
                start == 0 || scan.components.len() == 1,
                "an AC scan of several components",
            )?;
            ensure(low <= 13, "low bit of a scan")?;
            ensure(high == 0 || high == low + 1, "bits of a refinement")?;
        }
        for &index in &scan.components {
            let missing = &mut self.file.components[index].missing;
            ensure(start == 0 || missing[0].is_some(), "AC before DC")?;
            for left in &mut missing[start..=end] {
                let expected = if high == 0 { None } else { Some(high) };
                ensure(*left == expected, "a scan that does not follow the others")?;
                *left = Some(low);
            }
        }
        Ok(())
    }

    /// The segments with a known form: JFIF (T.871 10.1), Adobe, EXIF, ICC.
    fn applications(&self) -> Result<(), String> {
        let segments = &self.file.segments;
        let mut profile = Vec::new();
        for (index, (marker, data)) in segments.iter().enumerate() {
            match marker {
                0xE0 if data.starts_with(b"JFIF\0") => {
                    ensure(self.file.markers[1] == 0xE0 && index == 0, "JFIF not first")?;
                    ensure(data.len() >= 14, "length of JFIF")?;
                    ensure(data[5] == 1 && data[6] <= 2, "version of JFIF")?;
                    ensure(data[7] <= 2, "unit of the density")?;
                    ensure(word(data, 8)? > 0 && word(data, 10)? > 0, "density of 0")?;
                    let thumbnail = 3 * usize::from(data[12]) * usize::from(data[13]);
                    ensure(data.len() == 14 + thumbnail, "length of JFIF")?;
                    let count = self.file.components.len();
                    ensure(count == 1 || count == 3, "components of a JFIF file")?;
                    let ids = self.file.components.iter().map(|component| component.id);
                    ensure(ids.eq(1..=count as u8), "identifiers of a JFIF file")?;
                }
                0xEE if data.starts_with(b"Adobe") => {
                    ensure(data.len() == 12 && data[11] <= 2, "Adobe segment")?;
                }
                0xE1 if data.starts_with(b"Exif\0") => {
                    ensure(data.starts_with(b"Exif\0\0"), "prefix of EXIF")?;
                    let header = &data[6..];
                    let known = header.starts_with(b"II*\0") || header.starts_with(b"MM\0*");
                    ensure(known, "header of EXIF")?;
                }
                0xE2 if data.starts_with(b"ICC_PROFILE\0") => {
                    ensure(data.len() > 14, "an empty part of the ICC profile")?;
                    profile.push((data[12], data[13]));
                }
                _ => {}
            }
        }
        for (index, part) in profile.iter().enumerate() {
            let expected = (index as u8 + 1, profile.len() as u8);
            ensure(*part == expected, "numbers of the ICC parts")?;
        }
        Ok(())
    }
}

/// The difference with the last DC value (F.2.2.1).
fn difference(bits: &mut Bits, codes: &Codes) -> Result<i32, String> {
    let size = bits.symbol(codes)?;
    bits.signed(size.into())
}

/// F.2.2.
fn sequential(
    bits: &mut Bits,
    (dc, ac): &(Codes, Codes),
    last: &mut i32,
    block: &mut [i32; 64],
) -> Result<(), String> {
    *last += difference(bits, dc)?;
    check_dc(*last)?;
    block[0] = *last;
    let mut k = 1;
    let mut zeros = false;
    while k < 64 {
        let symbol = bits.symbol(ac)?;
        match (usize::from(symbol >> 4), symbol & 15) {
            (0, 0) => {
                // F.1.2.2.1: only zeros before another coefficient have this code.
                ensure(!zeros, "16 zeros before the end of a block")?;
                break;
            }
            (15, 0) => {
                k += 16;
                zeros = true;
                ensure(k < 64, "16 zeros at the end of a block")?;
            }
            (_, 0) => return Err("an AC symbol".into()),
            (run, size) => {
                k += run;
                zeros = false;
                // Table F.2.
                ensure(size <= 10, "size of an AC coefficient")?;
                ensure(k < 64, "too many coefficients")?;
                block[k] = bits.signed(size.into())?;
                k += 1;
            }
        }
    }
    Ok(())
}

/// 8-bit samples give quantized DC values of 11 bits (F.1.2.1: differences of 11 bits).
fn check_dc(value: i32) -> Result<(), String> {
    ensure((-1024..=1023).contains(&value), format!("DC of {value}"))
}

/// G.1.2.1.
fn dc(
    bits: &mut Bits,
    codes: &Codes,
    scan: &Scan,
    last: &mut i32,
    block: &mut [i32; 64],
) -> Result<(), String> {
    if scan.high == 0 {
        *last += difference(bits, codes)?;
        block[0] = *last << scan.low;
        check_dc(block[0])?;
    } else {
        block[0] |= (bits.bit()? as i32) << scan.low;
    }
    Ok(())
}

/// G.1.2.2: `run` counts the blocks that are still to come without a coefficient.
fn ac_first(
    bits: &mut Bits,
    codes: &Codes,
    scan: &Scan,
    run: &mut u32,
    block: &mut [i32; 64],
) -> Result<(), String> {
    if *run > 0 {
        *run -= 1;
        return Ok(());
    }
    let mut k = scan.start;
    let mut zeros = false;
    while k <= scan.end {
        let symbol = bits.symbol(codes)?;
        match (usize::from(symbol >> 4), symbol & 15) {
            (15, 0) => {
                k += 16;
                zeros = true;
                ensure(k <= scan.end, "16 zeros at the end of a band")?;
            }
            (size, 0) => {
                ensure(!zeros, "16 zeros before the end of a band")?;
                *run = (1 << size) - 1 + bits.receive(size as u32)?;
                break;
            }
            (skip, size) => {
                k += skip;
                zeros = false;
                ensure(size <= 10, "size of an AC coefficient")?;
                ensure(k <= scan.end, "too many coefficients")?;
                block[k] = bits.signed(size.into())? << scan.low;
                ensure(block[k].abs() < 1024, "an AC coefficient")?;
                k += 1;
            }
        }
    }
    Ok(())
}

/// G.1.2.3 and figure G.7.
fn ac_next(
    bits: &mut Bits,
    codes: &Codes,
    scan: &Scan,
    run: &mut u32,
    block: &mut [i32; 64],
) -> Result<(), String> {
    let one = 1 << scan.low;
    let refine = |bits: &mut Bits, value: &mut i32| {
        if bits.bit()? == 1 {
            *value += value.signum() * one;
        }
        Ok::<_, String>(())
    };
    let mut k = scan.start;
    while *run == 0 && k <= scan.end {
        let symbol = bits.symbol(codes)?;
        let (mut skip, size) = (symbol >> 4, symbol & 15);
        let new = match size {
            0 if skip < 15 => {
                *run = (1 << skip) + bits.receive(skip.into())?;
                break;
            }
            0 => None,
            1 => Some(if bits.bit()? == 1 { one } else { -one }),
            _ => return Err("size of a new coefficient".into()),
        };
        loop {
            ensure(k <= scan.end, "too many coefficients")?;
            let value = &mut block[k];
            k += 1;
            if *value != 0 {
                refine(bits, value)?;
            } else if skip > 0 {
                skip -= 1;
            } else {
                *value = new.unwrap_or(0);
                break;
            }
        }
    }
    if *run > 0 {
        for value in block[k.min(64)..=scan.end.max(k - 1)].iter_mut() {
            if *value != 0 {
                refine(bits, value)?;
            }
        }
        *run -= 1;
    }
    Ok(())
}

/// The samples of a component with the formula of A.3.3, before rounding, cut to its size.
pub fn samples(component: &Component) -> Vec<f64> {
    let mut cosines = [[0.0; 8]; 8];
    for (x, row) in cosines.iter_mut().enumerate() {
        for (u, value) in row.iter_mut().enumerate() {
            let scale = if u == 0 { 0.5f64.sqrt() } else { 1.0 };
            *value = scale / 2.0 * ((2 * x + 1) as f64 * u as f64 * PI / 16.0).cos();
        }
    }
    let order = zigzag();
    let table = component.quantization.expect("a scan");
    let stride = component.across * 8;
    let mut out = vec![0.0; stride * component.down * 8];
    for (index, block) in component.blocks.iter().enumerate() {
        let mut rows = [[0.0; 8]; 8];
        for (k, &value) in block.iter().enumerate().filter(|(_, value)| **value != 0) {
            let (v, u) = (order[k] / 8, order[k] % 8);
            let value = f64::from(value) * f64::from(table[k]);
            for (sum, cosine) in rows[v].iter_mut().zip(&cosines) {
                *sum += value * cosine[u];
            }
        }
        let start = index / component.across * 8 * stride + index % component.across * 8;
        for (y, cosine) in cosines.iter().enumerate() {
            for x in 0..8 {
                let sum: f64 = (0..8).map(|v| rows[v][x] * cosine[v]).sum();
                out[start + y * stride + x] = sum + 128.0;
            }
        }
    }
    (out.chunks(stride).take(component.height))
        .flat_map(|row| &row[..component.width])
        .copied()
        .collect()
}
