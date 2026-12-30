//! Writes the files that no encoder makes: segments one by one, and coefficients with the simplest
//! codes, all of 8 bits.

/// A marker segment.
pub fn segment(marker: u8, data: &[u8]) -> Vec<u8> {
    let length = (data.len() as u16 + 2).to_be_bytes();
    [&[0xFF, marker], &length[..], data].concat()
}

pub const SOI: [u8; 2] = [0xFF, 0xD8];
pub const EOI: [u8; 2] = [0xFF, 0xD9];

/// The `APP0` segment of JFIF, without a density.
pub fn jfif() -> Vec<u8> {
    segment(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0")
}

/// The `APP14` segment of Adobe, with its colour transform.
pub fn adobe(transform: u8) -> Vec<u8> {
    segment(
        0xEE,
        &[b"Adobe\0\x64\0\0\0\0".as_slice(), &[transform]].concat(),
    )
}

/// A quantization table with the same step for all coefficients.
pub fn dqt(table: u8, step: u8) -> Vec<u8> {
    segment(0xDB, &[&[table][..], &[step; 64]].concat())
}

/// Symbols of the tables of [`dht`]: the code of each one is its index.
pub fn symbols(class: u8) -> Vec<u8> {
    if class == 0 {
        return (0..=11).collect();
    }
    let sizes = (0..16).flat_map(|run| (1..=10).map(move |size| run << 4 | size));
    sizes.chain((0..16).map(|run| run << 4)).collect()
}

/// A Huffman table where every symbol has a code of 8 bits.
pub fn dht(class: u8, table: u8) -> Vec<u8> {
    let symbols = symbols(class);
    let mut data = vec![class << 4 | table];
    data.extend([0, 0, 0, 0, 0, 0, 0, symbols.len() as u8]);
    data.extend([0; 8]);
    data.extend(symbols);
    segment(0xC4, &data)
}

/// The tables with number 0.
pub fn tables(step: u8) -> Vec<u8> {
    [dqt(0, step), dht(0, 0), dht(1, 0)].concat()
}

/// A frame of components with these identifiers and factors, all with quantization table 0.
pub fn sof(marker: u8, width: u16, height: u16, components: &[(u8, u8, u8)]) -> Vec<u8> {
    let mut data = vec![8];
    data.extend(height.to_be_bytes());
    data.extend(width.to_be_bytes());
    data.push(components.len() as u8);
    for (id, h, v) in components {
        data.extend([*id, h << 4 | v, 0]);
    }
    segment(marker, &data)
}

/// The header of a scan of components with these identifiers, all with Huffman tables 0. `bits` are
/// the high and the low one, as in the file.
pub fn sos(ids: &[u8], start: u8, end: u8, bits: u8) -> Vec<u8> {
    let mut data = vec![ids.len() as u8];
    data.extend(ids.iter().flat_map(|&id| [id, 0]));
    data.extend([start, end, bits]);
    segment(0xDA, &data)
}

/// The data of a scan.
#[derive(Default)]
pub struct Bits {
    out: Vec<u8>,
    value: u32,
    count: u32,
}

impl Bits {
    pub fn put(&mut self, value: u32, count: u32) {
        for bit in (0..count).rev() {
            self.value = self.value << 1 | (value >> bit & 1);
            self.count += 1;
            if self.count == 8 {
                self.out.push(self.value as u8);
                if self.value == 0xFF {
                    self.out.push(0);
                }
                (self.value, self.count) = (0, 0);
            }
        }
    }

    /// A symbol with its 8-bit code of [`dht`].
    pub fn symbol(&mut self, class: u8, symbol: u8) {
        let code = symbols(class).iter().position(|&other| other == symbol);
        self.put(code.expect("a symbol of the table") as u32, 8);
    }

    fn number(&mut self, class: u8, run: u8, value: i32) {
        let size = 32 - value.unsigned_abs().leading_zeros();
        self.symbol(class, run << 4 | size as u8);
        let bits = if value < 0 {
            value + (1 << size) - 1
        } else {
            value
        };
        self.put(bits as u32, size);
    }

    /// A block of a sequential scan, in zigzag order, with the difference of its DC.
    pub fn block(&mut self, difference: i32, block: &[i32; 64]) {
        self.number(0, 0, difference);
        let mut run = 0;
        for &value in &block[1..] {
            if value == 0 {
                run += 1;
                continue;
            }
            while run > 15 {
                self.symbol(1, 0xF0);
                run -= 16;
            }
            self.number(1, run, value);
            run = 0;
        }
        if run > 0 {
            self.symbol(1, 0);
        }
    }

    /// Fills the last byte with ones, and adds a marker if there is one.
    pub fn end(&mut self, marker: Option<u8>) {
        while self.count > 0 {
            self.put(1, 1);
        }
        if let Some(marker) = marker {
            self.out.extend([0xFF, marker]);
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.end(None);
        self.out
    }
}

/// A component of [`Picture`].
pub struct Plane {
    pub id: u8,
    pub h: u8,
    pub v: u8,
    /// Blocks in zigzag order, with those that complete the last MCUs.
    pub blocks: Vec<[i32; 64]>,
}

/// A sequential picture made of its coefficients.
pub struct Picture {
    pub width: u16,
    pub height: u16,
    /// What comes before the tables, such as [`jfif`].
    pub head: Vec<u8>,
    pub step: u8,
    /// MCUs between restart markers, or 0.
    pub restart: u16,
    pub planes: Vec<Plane>,
}

impl Picture {
    /// A picture whose components have these identifiers and factors. `block` gives the
    /// coefficients of a component by column and row.
    pub fn new(
        (width, height): (u16, u16),
        factors: &[(u8, u8, u8)],
        mut block: impl FnMut(usize, usize, usize) -> [i32; 64],
    ) -> Self {
        let h_max = factors.iter().map(|f| f.1).max().unwrap();
        let v_max = factors.iter().map(|f| f.2).max().unwrap();
        let across = usize::from(width).div_ceil(8 * usize::from(h_max));
        let down = usize::from(height).div_ceil(8 * usize::from(v_max));
        let planes = (factors.iter().enumerate()).map(|(index, &(id, h, v))| {
            let (columns, rows) = (across * usize::from(h), down * usize::from(v));
            let places = (0..rows).flat_map(|y| (0..columns).map(move |x| (x, y)));
            Plane {
                id,
                h,
                v,
                blocks: places.map(|(x, y)| block(index, x, y)).collect(),
            }
        });
        let planes = planes.collect();
        Self {
            width,
            height,
            head: Vec::new(),
            step: 1,
            restart: 0,
            planes,
        }
    }

    /// The file, with one scan for each group of components.
    pub fn file(&self, scans: &[&[usize]]) -> Vec<u8> {
        let components: Vec<_> = self.planes.iter().map(|p| (p.id, p.h, p.v)).collect();
        let mut out = [&SOI[..], &self.head, &tables(self.step)].concat();
        out.extend(sof(0xC0, self.width, self.height, &components));
        if self.restart > 0 {
            out.extend(segment(0xDD, &self.restart.to_be_bytes()));
        }
        let h_max = self.planes.iter().map(|p| p.h).max().unwrap();
        let v_max = self.planes.iter().map(|p| p.v).max().unwrap();
        let across = usize::from(self.width).div_ceil(8 * usize::from(h_max));
        for scan in scans {
            let ids: Vec<_> = scan.iter().map(|&index| self.planes[index].id).collect();
            out.extend(sos(&ids, 0, 63, 0));
            // Blocks of each unit: those of an MCU, or one if the component is alone.
            let mut units: Vec<Vec<(usize, usize)>> = Vec::new();
            if let [index] = **scan {
                let plane = &self.planes[index];
                let size = |side: u16, factor: u8, most: u8| {
                    (usize::from(side) * usize::from(factor))
                        .div_ceil(most.into())
                        .div_ceil(8)
                };
                let (w, h) = (
                    size(self.width, plane.h, h_max),
                    size(self.height, plane.v, v_max),
                );
                let stride = across * usize::from(plane.h);
                units.extend(
                    (0..h).flat_map(|y| (0..w).map(move |x| vec![(index, y * stride + x)])),
                );
            } else {
                let down = usize::from(self.height).div_ceil(8 * usize::from(v_max));
                for (y, x) in (0..down).flat_map(|y| (0..across).map(move |x| (y, x))) {
                    let mut unit = Vec::new();
                    for &index in *scan {
                        let plane = &self.planes[index];
                        let (h, v) = (usize::from(plane.h), usize::from(plane.v));
                        for block in 0..h * v {
                            let (column, row) = (x * h + block % h, y * v + block / h);
                            unit.push((index, row * across * h + column));
                        }
                    }
                    units.push(unit);
                }
            }
            let mut bits = Bits::default();
            let mut last = [0; 4];
            for (number, unit) in units.iter().enumerate() {
                let restart = usize::from(self.restart);
                if restart > 0 && number > 0 && number % restart == 0 {
                    bits.end(Some(0xD0 + ((number / restart - 1) % 8) as u8));
                    last = [0; 4];
                }
                for &(index, block) in unit {
                    let block = &self.planes[index].blocks[block];
                    bits.block(block[0] - last[index], block);
                    last[index] = block[0];
                }
            }
            out.extend(bits.finish());
        }
        out.extend(EOI);
        out
    }
}
