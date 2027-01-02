//! Decoding of uncompressed images (`unci`, ISO/IEC 23001-17).
//!
//! Supports unsigned, signed, and floating-point components (1 to 16 bits, plus 32-bit float),
//! big- and little-endian byte order, block packing (`block_size`), generic compression (`cmpC`:
//! `brot`, `defl`, `zlib`), component/pixel/mixed/row/tile-component interleave, tiles, and chroma
//! subsampling.

use crate::color::{ColorParams, effective_rgb_depth, frame_view_to_rgba_sized_with_transfer};
use crate::hevc::DecodedFrameView;
use crate::hevc::Frame;
use crate::{Error, Image, Options, Sample, check_size};
use heifer_isobmff::boxes::{ColorInfo, Property, UncompressedConfig};
use heifer_isobmff::{HeifFile, ItemId};

/// Reads samples packed most-significant bit first.
struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn position(&self) -> usize {
        self.bit
    }

    fn truncated() -> Error {
        Error::Invalid("uncompressed image data is truncated")
    }

    fn read(&mut self, bits: u16) -> Result<u16, Error> {
        let mut value = 0u32;
        for _ in 0..bits {
            let byte = self.data.get(self.bit / 8).ok_or_else(Self::truncated)?;
            let shift = 7 - self.bit % 8;
            value = (value << 1) | u32::from((byte >> shift) & 1);
            self.bit += 1;
        }
        Ok(value as u16)
    }

    fn skip_bits(&mut self, bits: usize) -> Result<(), Error> {
        let end = self.bit.checked_add(bits).ok_or_else(Self::truncated)?;
        let total = self.data.len().checked_mul(8).ok_or_else(Self::truncated)?;
        if end > total {
            return Err(Self::truncated());
        }
        self.bit = end;
        Ok(())
    }

    fn skip_to_byte_boundary(&mut self) -> Result<(), Error> {
        let pad = (8 - self.bit % 8) % 8;
        self.skip_bits(pad)
    }

    /// Pads the current row, from its first bit at `start`, to `alignment` bytes.
    fn align_row(&mut self, start: usize, alignment: u32) -> Result<(), Error> {
        self.skip_to_byte_boundary()?;
        self.align_from(start, alignment)
    }

    /// Pads the current pixel, from its first bit at `start`, to `pixel_size` bytes.
    fn align_pixel(&mut self, start: usize, pixel_size: u32) -> Result<(), Error> {
        if pixel_size == 0 {
            return Ok(());
        }
        let bits = self.bit - start;
        let target = usize::try_from(pixel_size)
            .map_err(|_| Self::truncated())?
            .checked_mul(8)
            .ok_or_else(Self::truncated)?;
        if bits > target {
            return Err(Error::Invalid(
                "uncompressed pixel is larger than `pixel_size`",
            ));
        }
        self.skip_bits(target - bits)
    }

    /// Pads up to the next multiple of `alignment` bytes, counted from `start`.
    fn align_from(&mut self, start: usize, alignment: u32) -> Result<(), Error> {
        if alignment == 0 {
            return Ok(());
        }
        let alignment = usize::try_from(alignment).map_err(|_| Self::truncated())?;
        let bytes = self.bit / 8 - start / 8;
        let pad = (alignment - bytes % alignment) % alignment;
        self.skip_bits(pad * 8)
    }
}

/// What one coded component holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Mono,
    Luma,
    Cb,
    Cr,
    Red,
    Green,
    Blue,
    Alpha,
    Cyan,
    Magenta,
    Yellow,
    Black,
    /// A component heifer does not use (padded, depth, palette...): its samples are skipped.
    Unused,
}

impl Role {
    /// Index of the plane of this component, if it has one.
    fn plane(self) -> Option<usize> {
        match self {
            Self::Mono => Some(0),
            Self::Luma => Some(1),
            Self::Cb => Some(2),
            Self::Cr => Some(3),
            Self::Red => Some(4),
            Self::Green => Some(5),
            Self::Blue => Some(6),
            Self::Alpha => Some(7),
            Self::Cyan => Some(8),
            Self::Magenta => Some(9),
            Self::Yellow => Some(10),
            Self::Black => Some(11),
            Self::Unused => None,
        }
    }

    fn is_chroma(self) -> bool {
        matches!(self, Self::Cb | Self::Cr)
    }
}

fn role_of(component_type: u16) -> Role {
    match component_type {
        0 => Role::Mono,
        1 => Role::Luma,
        2 => Role::Cb,
        3 => Role::Cr,
        4 => Role::Red,
        5 => Role::Green,
        6 => Role::Blue,
        7 => Role::Alpha,
        13 => Role::Cyan,
        14 => Role::Magenta,
        15 => Role::Yellow,
        16 => Role::Black,
        _ => Role::Unused,
    }
}

/// A component of the frame, with the layout of its samples.
struct Entry {
    role: Role,
    bit_depth: u16,
    raw_bit_depth: u16,
    align_size: u8,
    format: u8,
    little_endian: bool,
    /// Width of one tile, in samples of this component.
    tile_width: u32,
    /// Height of one tile, in samples of this component.
    tile_height: u32,
}

struct Plane {
    width: u32,
    height: u32,
    data: Vec<u16>,
}

impl Plane {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            data: vec![0; width as usize * height as usize],
        }
    }

    fn set(&mut self, x: u32, y: u32, value: u16) {
        if x < self.width && y < self.height {
            self.data[y as usize * self.width as usize + x as usize] = value;
        }
    }

    fn get(&self, x: u32, y: u32) -> u16 {
        self.data[y as usize * self.width as usize + x as usize]
    }
}

fn unsupported(reason: &str) -> Error {
    Error::Unsupported(format!("uncompressed image {reason}"))
}

/// Collects at most `limit` bytes: the first one over it is an error, which stops the
/// decompression.
#[cfg(feature = "unci-compression")]
struct Bounded {
    bytes: Vec<u8>,
    limit: usize,
    /// A write was refused.
    full: bool,
}

#[cfg(feature = "unci-compression")]
impl Bounded {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            full: false,
        }
    }
}

#[cfg(feature = "unci-compression")]
impl std::io::Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            self.full = true;
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn decompress_cmpc(
    file: &HeifFile<'_>,
    id: ItemId,
    raw: &[u8],
    max_output: usize,
) -> Result<Option<Vec<u8>>, Error> {
    let Some(cmp_c) = file.item_properties(id)?.find_map(|p| match p {
        Property::Unknown(t, payload) if &t.0 == b"cmpC" => Some(payload.as_slice()),
        _ => None,
    }) else {
        return Ok(None);
    };
    let compression_type = if cmp_c.len() == 4 {
        &cmp_c[0..4]
    } else if cmp_c.len() >= 8 {
        &cmp_c[4..8]
    } else {
        return Err(Error::Invalid("truncated `cmpC` property"));
    };
    #[cfg(feature = "unci-compression")]
    {
        let out = match compression_type {
            b"defl" | b"zlib" => {
                heifer_deflate::decode_to_vec(raw, max_output).map_err(|error| match error {
                    heifer_deflate::Error::TooLarge => {
                        unsupported("exceeds decompressed size limit")
                    }
                    _ => Error::Invalid("invalid deflate payload in `unci` item"),
                })?
            }
            b"brot" => {
                let mut out = Bounded::new(max_output);
                let result = brotli_decompressor::BrotliDecompress(&mut &raw[..], &mut out);
                if out.full {
                    return Err(unsupported("exceeds decompressed size limit"));
                }
                result.map_err(|_| Error::Invalid("invalid brotli payload in `unci` item"))?;
                out.bytes
            }
            _ => return Err(unsupported("with unknown generic compression type")),
        };
        Ok(Some(out))
    }
    #[cfg(not(feature = "unci-compression"))]
    {
        let _ = (raw, max_output);
        match compression_type {
            b"defl" | b"zlib" | b"brot" => Err(unsupported(
                "compressed `unci` items require the `unci-compression` feature",
            )),
            _ => Err(unsupported("with unknown generic compression type")),
        }
    }
}

/// Bytes that the data of an image may expand to.
fn max_expanded((width, height): (u32, u32), config: &UncompressedConfig) -> usize {
    (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(config.components.len().max(1))
        .saturating_mul(4)
        .saturating_add(1024 * 1024)
}

/// What expanding the data of a compressed `unci` item costs, in bytes of coded data that take as
/// long to decode: a few bytes can expand to a megabyte, each time a grid repeats them.
pub(crate) fn expansion(file: &HeifFile<'_>, id: ItemId) -> Result<u64, Error> {
    let compressed = |p: &Property| matches!(p, Property::Unknown(t, _) if t.0 == *b"cmpC");
    if file.item(id)?.item_type.0 != *b"unci" || !file.item_properties(id)?.any(compressed) {
        return Ok(0);
    }
    Ok(
        match (file.image_size(id)?, file.uncompressed_config(id)?) {
            (Some(size), Some(config)) => max_expanded(size, config) as u64 / 256,
            _ => 0,
        },
    )
}

/// Decodes an uncompressed image item, as a primary image or as an auxiliary one, and gives its
/// whole size: the image may end where the clean aperture does.
pub(crate) fn decode<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    options: &Options,
) -> Result<(Image<S>, (u32, u32)), Error> {
    let config = file.uncompressed_config(id)?.ok_or_else(|| {
        Error::Unsupported("uncompressed image item without `uncC` configuration".into())
    })?;
    let (width, height) = file.image_size(id)?.ok_or(Error::Invalid(
        "uncompressed image without an `ispe` property",
    ))?;
    check_size(width, height, options.max_canvas_for::<S>())?;

    let raw_data = file.item_data(id)?;
    let max_output = max_expanded((width, height), config);
    let decompressed = decompress_cmpc(file, id, raw_data.as_ref(), max_output)?;
    let mut owned_data = decompressed.unwrap_or_else(|| raw_data.as_ref().to_vec());
    if config.block_size > 1 && config.block_little_endian {
        let bs = usize::from(config.block_size);
        for chunk in owned_data.chunks_exact_mut(bs) {
            chunk.reverse();
        }
    }
    let data = owned_data.as_slice();
    let frame = layout(file, id, config, width, height, data)?;
    let mut reader = frame.reader;
    let entries = frame.entries;
    let mut planes = frame.planes;
    let mode = frame.mode;

    let tile_width = width / config.columns;
    let tile_height = height / config.rows;
    if mode == Mode::TileComponent {
        // Tile-component interleave stores all tiles of one component before the next
        // component, unlike the other modes, which store all components of one tile.
        for entry in &entries {
            for tile_row in 0..config.rows {
                for tile_col in 0..config.columns {
                    let tile_start = reader.position();
                    decode_component_rows(
                        &mut reader,
                        entry,
                        &mut planes,
                        config.row_align_size,
                        tile_col,
                        tile_row,
                        entry.tile_width,
                        entry.tile_height,
                    )?;
                    reader.align_from(tile_start, config.tile_align_size)?;
                }
            }
        }
    } else {
        for tile_row in 0..config.rows {
            for tile_col in 0..config.columns {
                decode_tile(
                    &mut reader,
                    &entries,
                    &mut planes,
                    config,
                    mode,
                    tile_col,
                    tile_row,
                    tile_width,
                    tile_height,
                )?;
            }
        }
    }

    let image = compose::<S>(
        file,
        id,
        width,
        height,
        config.sampling,
        &entries,
        &mut planes,
    )?;
    Ok((image, (width, height)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Component,
    Pixel,
    Mixed,
    Row,
    TileComponent,
}

/// A validated frame, ready to decode.
struct FrameLayout<'a> {
    reader: BitReader<'a>,
    entries: Vec<Entry>,
    planes: [Option<Plane>; 12],
    mode: Mode,
}

/// Validates `config` for `id` and returns `(mode, entries)` without reading pixel data.
fn validate_entries(
    file: &HeifFile<'_>,
    id: ItemId,
    config: &UncompressedConfig,
    width: u32,
    height: u32,
) -> Result<(Mode, Vec<Entry>), Error> {
    if config.version != 0 {
        return Err(unsupported(&format!(
            "configuration version {}",
            config.version
        )));
    }
    if config.components.is_empty() || config.components.len() > 4 {
        return Err(unsupported(&format!(
            "with {} components",
            config.components.len()
        )));
    }
    for component in &config.components {
        match component.format {
            0 | 1 => {
                if component.bit_depth == 0 || component.bit_depth > 16 {
                    return Err(unsupported(&format!(
                        "component bit depth {}",
                        component.bit_depth
                    )));
                }
            }
            2 => {
                if !matches!(component.bit_depth, 16 | 32) {
                    return Err(unsupported(&format!(
                        "float component bit depth {}",
                        component.bit_depth
                    )));
                }
            }
            other => return Err(unsupported(&format!("component format {other}"))),
        }
    }
    if config.columns == 0 || config.rows == 0 {
        return Err(Error::Invalid("uncompressed image with no tiles"));
    }
    if width % config.columns != 0 || height % config.rows != 0 {
        return Err(unsupported("with partial edge tiles"));
    }

    let mode = match config.interleave {
        0 => Mode::Component,
        1 => Mode::Pixel,
        2 => Mode::Mixed,
        3 => Mode::Row,
        4 => Mode::TileComponent,
        5 => return Err(unsupported("with multi-Y pixel interleave")),
        other => return Err(unsupported(&format!("interleave mode {other}"))),
    };
    if config.sampling > 3 {
        return Err(unsupported(&format!(
            "subsampling mode {}",
            config.sampling
        )));
    }
    if config.pixel_size != 0 && mode != Mode::Pixel {
        return Err(unsupported("with `pixel_size` outside pixel interleave"));
    }
    if mode == Mode::Mixed && !matches!(config.sampling, 1 | 2) {
        return Err(unsupported(
            "with mixed interleave without 4:2:2 or 4:2:0 subsampling",
        ));
    }
    if matches!(mode, Mode::Pixel | Mode::Row) && config.sampling != 0 {
        return Err(unsupported("with subsampling and pixel or row interleave"));
    }

    let descriptions = file.component_descriptions(id)?;
    let count = config.components.len();
    let mut entries = Vec::with_capacity(count);
    let mut seen = [false; 12];
    for (position, component) in config.components.iter().enumerate() {
        let role = match &descriptions {
            Some(descriptions) => {
                let description = descriptions
                    .components
                    .get(usize::from(component.index))
                    .ok_or(Error::Invalid(
                        "uncompressed component index is out of range",
                    ))?;
                role_of(description.component_type)
            }
            None => fallback_role(position, count),
        };
        if let Some(plane) = role.plane() {
            if seen[plane] {
                return Err(Error::Invalid(
                    "uncompressed image with a duplicate component",
                ));
            }
            seen[plane] = true;
        }
        let (component_width, component_height) =
            component_size(role, config.sampling, width, height)?;
        if component_width % config.columns != 0 || component_height % config.rows != 0 {
            return Err(unsupported("with partial edge tiles"));
        }
        entries.push(Entry {
            role,
            bit_depth: if component.format == 2 && component.bit_depth == 32 {
                16
            } else {
                component.bit_depth
            },
            raw_bit_depth: component.bit_depth,
            align_size: component.align_size,
            format: component.format,
            little_endian: config.components_little_endian,
            tile_width: component_width / config.columns,
            tile_height: component_height / config.rows,
        });
    }

    let has_rgb = seen[4] && seen[5] && seen[6];
    let any_rgb = seen[4] || seen[5] || seen[6];
    let has_ycbcr = seen[1] && seen[2] && seen[3];
    let any_ycbcr = seen[1] || seen[2] || seen[3];
    let has_cmyk = seen[8] && seen[9] && seen[10] && seen[11];
    let any_cmyk = seen[8] || seen[9] || seen[10] || seen[11];
    if any_cmyk && (!has_cmyk || any_rgb || any_ycbcr || seen[0]) {
        return Err(unsupported("without a complete CMYK component set"));
    }
    if has_cmyk && seen[7] {
        return Err(unsupported("with CMYK and an alpha channel"));
    }
    if any_rgb && (!has_rgb || any_ycbcr || seen[0] || any_cmyk) {
        return Err(unsupported("without a complete RGB component set"));
    }
    let luma_only = seen[1] && !seen[2] && !seen[3];
    if any_ycbcr && (!(has_ycbcr || luma_only) || seen[0] || any_cmyk) {
        return Err(unsupported("without a complete YCbCr component set"));
    }
    if config.sampling != 0 && !has_ycbcr {
        return Err(unsupported(
            "with subsampling but no complete YCbCr component set",
        ));
    }
    if !has_rgb && !has_ycbcr && !has_cmyk && !seen[0] && !seen[1] {
        return Err(unsupported("without a component heifer understands"));
    }
    Ok((mode, entries))
}

/// Returns `(width, height, bit_depth, has_alpha)` for an `unci` item without reading pixel data.
pub(crate) fn info(file: &HeifFile<'_>, id: ItemId) -> Result<(u32, u32, u8, bool), Error> {
    let config = file.uncompressed_config(id)?.ok_or(Error::Invalid(
        "uncompressed image without an `uncC` property",
    ))?;
    let (width, height) = file.image_size(id)?.ok_or(Error::Invalid(
        "uncompressed image without an `ispe` property",
    ))?;
    if width == 0 || height == 0 {
        return Err(Error::Invalid("image size is zero or too large"));
    }
    let (_, entries) = validate_entries(file, id, config, width, height)?;
    let has_alpha = entries.iter().any(|entry| entry.role == Role::Alpha);
    if entries.iter().any(|entry| entry.role == Role::Red) {
        let red = entry_of(&entries, Role::Red)?;
        let green = entry_of(&entries, Role::Green)?;
        let blue = entry_of(&entries, Role::Blue)?;
        let bit_depth = red.bit_depth.max(green.bit_depth).max(blue.bit_depth) as u8;
        return Ok((width, height, bit_depth, has_alpha));
    }
    if entries.iter().any(|entry| entry.role == Role::Luma) {
        let luma = entry_of(&entries, Role::Luma)?;
        if !entries.iter().any(|entry| entry.role == Role::Cb) {
            return Ok((width, height, luma.bit_depth as u8, has_alpha));
        }
        let cb = entry_of(&entries, Role::Cb)?;
        let cr = entry_of(&entries, Role::Cr)?;
        let bit_depth = luma.bit_depth.max(cb.bit_depth).max(cr.bit_depth) as u8;
        let (params, _) = color_params_and_transfer(file, id)?;
        let bit_depth = effective_rgb_depth(bit_depth, params.matrix);
        return Ok((width, height, bit_depth, has_alpha));
    }
    if entries.iter().any(|entry| entry.role == Role::Cyan) {
        let cyan = entry_of(&entries, Role::Cyan)?;
        let magenta = entry_of(&entries, Role::Magenta)?;
        let yellow = entry_of(&entries, Role::Yellow)?;
        let black = entry_of(&entries, Role::Black)?;
        let bit_depth = cyan
            .bit_depth
            .max(magenta.bit_depth)
            .max(yellow.bit_depth)
            .max(black.bit_depth) as u8;
        return Ok((width, height, bit_depth, false));
    }
    if let Some(mono) = entries.iter().find(|entry| entry.role == Role::Mono) {
        return Ok((width, height, mono.bit_depth as u8, has_alpha));
    }
    Err(unsupported("without an image component"))
}

/// Validates the frame and returns its entries, planes and interleave mode.
fn layout<'a>(
    file: &HeifFile<'_>,
    id: ItemId,
    config: &UncompressedConfig,
    width: u32,
    height: u32,
    data: &'a [u8],
) -> Result<FrameLayout<'a>, Error> {
    let (mode, entries) = validate_entries(file, id, config, width, height)?;

    // Every component stores at least its samples' bits: check that before allocating planes
    // from the declared size, which a few bytes could otherwise set to gigabytes.
    let mut min_bits = 0u64;
    for entry in &entries {
        let (w, h) = component_size(entry.role, config.sampling, width, height)?;
        min_bits =
            min_bits.saturating_add(u64::from(w) * u64::from(h) * u64::from(entry.bit_depth));
    }
    if (data.len() as u64).saturating_mul(8) < min_bits {
        return Err(Error::Invalid("uncompressed image data is truncated"));
    }

    let mut planes: [Option<Plane>; 12] = std::array::from_fn(|_| None);
    for entry in &entries {
        if let Some(index) = entry.role.plane() {
            let (w, h) = component_size(entry.role, config.sampling, width, height)?;
            planes[index] = Some(Plane::new(w, h));
        }
    }

    Ok(FrameLayout {
        reader: BitReader::new(data),
        entries,
        planes,
        mode,
    })
}

/// Role of a component when the file has no `cmpd` box: the usual layouts.
fn fallback_role(position: usize, count: usize) -> Role {
    match (count, position) {
        (1, _) => Role::Mono,
        (2, 0) => Role::Mono,
        (2, 1) => Role::Alpha,
        (3, 0) => Role::Red,
        (3, 1) => Role::Green,
        (3, 2) => Role::Blue,
        (4, 0) => Role::Red,
        (4, 1) => Role::Green,
        (4, 2) => Role::Blue,
        (4, _) => Role::Alpha,
        _ => Role::Unused,
    }
}

/// Width and height of a component, accounting for chroma subsampling.
fn component_size(role: Role, sampling: u8, width: u32, height: u32) -> Result<(u32, u32), Error> {
    let (sw, sh) = if role.is_chroma() {
        match sampling {
            0 => (1, 1),
            1 => (2, 1),
            2 => (2, 2),
            3 => (4, 1),
            _ => return Err(unsupported(&format!("subsampling mode {sampling}"))),
        }
    } else {
        (1, 1)
    };
    if width % sw != 0 || height % sh != 0 {
        return Err(unsupported("whose subsampled size is not a whole number"));
    }
    Ok((width / sw, height / sh))
}

fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1F);
    let mant = u32::from(bits & 0x03FF);
    let out_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e = 113u32;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((m & 0x03FF) << 13)
        }
    } else if exp == 31 {
        sign | (0xFF << 23) | (mant << 13)
    } else {
        sign | ((exp + 112) << 23) | (mant << 13)
    };
    f32::from_bits(out_bits)
}

fn read_u32_bits(reader: &mut BitReader<'_>, bits: u16, little_endian: bool) -> Result<u32, Error> {
    if little_endian && bits.is_multiple_of(8) && bits > 8 {
        reader.skip_to_byte_boundary()?;
        let bytes = usize::from(bits / 8);
        let mut val = 0u32;
        for i in 0..bytes {
            let b = reader.read(8)? as u32;
            val |= b << (8 * i);
        }
        return Ok(val);
    }
    let mut val = 0u32;
    let hi = bits.saturating_sub(16);
    if hi > 0 {
        val = u32::from(reader.read(hi)?) << 16;
    }
    val |= u32::from(reader.read(bits.min(16))?);
    Ok(val)
}

fn read_sample(reader: &mut BitReader<'_>, entry: &Entry) -> Result<u16, Error> {
    let raw_bits = entry.raw_bit_depth;
    if entry.align_size != 0 {
        reader.skip_to_byte_boundary()?;
        let pad = usize::from(entry.align_size) * 8 - usize::from(raw_bits);
        reader.skip_bits(pad)?;
    }
    let raw = read_u32_bits(reader, raw_bits, entry.little_endian)?;
    match entry.format {
        0 => Ok(raw as u16),
        1 => {
            // Signed two's-complement -> biased unsigned.
            let sign_bit = 1u32 << (raw_bits - 1);
            Ok(((raw ^ sign_bit) & ((1u32 << raw_bits) - 1)) as u16)
        }
        2 => {
            let f = if raw_bits == 16 {
                f16_to_f32(raw as u16)
            } else {
                f32::from_bits(raw)
            };
            let norm = if f.is_nan() { 0.0 } else { f.clamp(0.0, 1.0) };
            Ok((norm * 65535.0).round() as u16)
        }
        _ => Ok(raw as u16),
    }
}

fn store(planes: &mut [Option<Plane>; 12], entry: &Entry, x: u32, y: u32, value: u16) {
    if let Some(index) = entry.role.plane() {
        if let Some(plane) = &mut planes[index] {
            plane.set(x, y, value);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_tile(
    reader: &mut BitReader<'_>,
    entries: &[Entry],
    planes: &mut [Option<Plane>; 12],
    config: &UncompressedConfig,
    mode: Mode,
    tile_col: u32,
    tile_row: u32,
    tile_width: u32,
    tile_height: u32,
) -> Result<(), Error> {
    let align = config.row_align_size;
    match mode {
        Mode::Component => {
            let tile_start = reader.position();
            for entry in entries {
                decode_component_rows(
                    reader,
                    entry,
                    planes,
                    align,
                    tile_col,
                    tile_row,
                    entry.tile_width,
                    entry.tile_height,
                )?;
            }
            reader.align_from(tile_start, config.tile_align_size)?;
        }
        Mode::TileComponent => {
            unreachable!("tile-component interleave is decoded component by component")
        }
        Mode::Row => {
            let tile_start = reader.position();
            for y in 0..tile_height {
                for entry in entries {
                    let row_start = reader.position();
                    for x in 0..tile_width {
                        let value = read_sample(reader, entry)?;
                        store(
                            planes,
                            entry,
                            tile_col * entry.tile_width + x,
                            tile_row * tile_height + y,
                            value,
                        );
                    }
                    reader.align_row(row_start, align)?;
                }
            }
            reader.align_from(tile_start, config.tile_align_size)?;
        }
        Mode::Pixel => {
            let tile_start = reader.position();
            for y in 0..tile_height {
                let row_start = reader.position();
                for x in 0..tile_width {
                    let pixel_start = reader.position();
                    for entry in entries {
                        let value = read_sample(reader, entry)?;
                        store(
                            planes,
                            entry,
                            tile_col * tile_width + x,
                            tile_row * tile_height + y,
                            value,
                        );
                    }
                    reader.align_pixel(pixel_start, config.pixel_size)?;
                }
                reader.align_row(row_start, align)?;
            }
            reader.align_from(tile_start, config.tile_align_size)?;
        }
        Mode::Mixed => {
            let tile_start = reader.position();
            let mut chroma_done = false;
            for entry in entries {
                if entry.role.is_chroma() {
                    if chroma_done {
                        continue;
                    }
                    chroma_done = true;
                    let chroma: Vec<&Entry> = entries
                        .iter()
                        .filter(|entry| entry.role.is_chroma())
                        .collect();
                    let (cwidth, cheight) = (entry.tile_width, entry.tile_height);
                    for y in 0..cheight {
                        let row_start = reader.position();
                        for x in 0..cwidth {
                            for chroma_entry in &chroma {
                                let value = read_sample(reader, chroma_entry)?;
                                store(
                                    planes,
                                    chroma_entry,
                                    tile_col * chroma_entry.tile_width + x,
                                    tile_row * chroma_entry.tile_height + y,
                                    value,
                                );
                            }
                        }
                        reader.align_row(row_start, align)?;
                    }
                } else {
                    decode_component_rows(
                        reader,
                        entry,
                        planes,
                        align,
                        tile_col,
                        tile_row,
                        entry.tile_width,
                        entry.tile_height,
                    )?;
                }
            }
            reader.align_from(tile_start, config.tile_align_size)?;
        }
    }
    Ok(())
}

/// Decodes one component of a tile, row by row, as component and mixed interleave store it.
#[allow(clippy::too_many_arguments)]
fn decode_component_rows(
    reader: &mut BitReader<'_>,
    entry: &Entry,
    planes: &mut [Option<Plane>; 12],
    row_align_size: u32,
    tile_col: u32,
    tile_row: u32,
    tile_width: u32,
    tile_height: u32,
) -> Result<(), Error> {
    for y in 0..tile_height {
        let row_start = reader.position();
        for x in 0..tile_width {
            let value = read_sample(reader, entry)?;
            store(
                planes,
                entry,
                tile_col * tile_width + x,
                tile_row * tile_height + y,
                value,
            );
        }
        reader.align_row(row_start, row_align_size)?;
    }
    Ok(())
}

/// Builds the RGBA image from the decoded planes.
fn compose<S: Sample>(
    file: &HeifFile<'_>,
    id: ItemId,
    width: u32,
    height: u32,
    sampling: u8,
    entries: &[Entry],
    planes: &mut [Option<Plane>; 12],
) -> Result<Image<S>, Error> {
    let has_cmyk = entries.iter().any(|entry| entry.role == Role::Cyan);
    if has_cmyk {
        let cyan = entry_of(entries, Role::Cyan)?;
        let magenta = entry_of(entries, Role::Magenta)?;
        let yellow = entry_of(entries, Role::Yellow)?;
        let black = entry_of(entries, Role::Black)?;
        let coded = cyan
            .bit_depth
            .max(magenta.bit_depth)
            .max(yellow.bit_depth)
            .max(black.bit_depth);
        let depth = S::depth(coded as u8);
        let mut image = Image::filled_samples(width, height, depth, [S::default(); 4]);
        let max = image.max_value();
        for y in 0..height {
            for x in 0..width {
                let i = (y as usize * width as usize + x as usize) * 4;
                image.data[i] = scale(
                    plane_sample(planes, Role::Cyan, x, y),
                    cyan.bit_depth,
                    depth,
                    max,
                );
                image.data[i + 1] = scale(
                    plane_sample(planes, Role::Magenta, x, y),
                    magenta.bit_depth,
                    depth,
                    max,
                );
                image.data[i + 2] = scale(
                    plane_sample(planes, Role::Yellow, x, y),
                    yellow.bit_depth,
                    depth,
                    max,
                );
                image.data[i + 3] = scale(
                    plane_sample(planes, Role::Black, x, y),
                    black.bit_depth,
                    depth,
                    max,
                );
            }
        }
        image.has_alpha = false;
        return Ok(image);
    }
    let has_rgb = entries.iter().any(|entry| entry.role == Role::Red);
    if has_rgb {
        let red = entry_of(entries, Role::Red)?;
        let green = entry_of(entries, Role::Green)?;
        let blue = entry_of(entries, Role::Blue)?;
        let coded = red.bit_depth.max(green.bit_depth).max(blue.bit_depth);
        let depth = S::depth(coded as u8);
        let mut image = Image::filled_samples(width, height, depth, [S::default(); 4]);
        let max = image.max_value();
        let alpha_entry = entry_of(entries, Role::Alpha).ok();
        for y in 0..height {
            for x in 0..width {
                let i = (y as usize * width as usize + x as usize) * 4;
                image.data[i] = scale(
                    plane_sample(planes, Role::Red, x, y),
                    red.bit_depth,
                    depth,
                    max,
                );
                image.data[i + 1] = scale(
                    plane_sample(planes, Role::Green, x, y),
                    green.bit_depth,
                    depth,
                    max,
                );
                image.data[i + 2] = scale(
                    plane_sample(planes, Role::Blue, x, y),
                    blue.bit_depth,
                    depth,
                    max,
                );
                image.data[i + 3] = match alpha_entry {
                    Some(entry) => scale(
                        plane_sample(planes, Role::Alpha, x, y),
                        entry.bit_depth,
                        depth,
                        max,
                    ),
                    None => S::from_u16(max),
                };
            }
        }
        image.has_alpha = alpha_entry.is_some();
        return Ok(image);
    }

    if entries.iter().any(|entry| entry.role == Role::Luma) {
        let luma = entry_of(entries, Role::Luma)?;
        if !entries.iter().any(|entry| entry.role == Role::Cb) {
            let mut image = mono_image::<S>(width, height, luma.bit_depth, planes, Role::Luma);
            attach_alpha(&mut image, entries, planes)?;
            return Ok(image);
        }
        let cb = entry_of(entries, Role::Cb)?;
        let cr = entry_of(entries, Role::Cr)?;
        let chroma_depth = cb.bit_depth.max(cr.bit_depth);
        let mut cb_plane = planes[Role::Cb.plane().unwrap()]
            .take()
            .ok_or(Error::Invalid("missing uncompressed chroma plane"))?;
        let mut cr_plane = planes[Role::Cr.plane().unwrap()]
            .take()
            .ok_or(Error::Invalid("missing uncompressed chroma plane"))?;
        rescale_plane(&mut cb_plane, cb.bit_depth, chroma_depth);
        rescale_plane(&mut cr_plane, cr.bit_depth, chroma_depth);
        let (params, transfer) = color_params_and_transfer(file, id)?;
        let params = crate::resolve_matrix(file, id, params)?;
        let frame = Frame {
            widths: [width, cb_plane.width, cb_plane.width],
            heights: [height, cb_plane.height, cb_plane.height],
            planes: [
                planes[Role::Luma.plane().unwrap()]
                    .take()
                    .ok_or(Error::Invalid("missing uncompressed luma plane"))?
                    .data,
                cb_plane.data,
                cr_plane.data,
            ],
            bit_depth: [luma.bit_depth as u8, chroma_depth as u8],
            chroma_format: match sampling {
                1 => 2,
                2 => 1,
                _ => 3,
            },
            full_range: params.full_range,
            matrix_coeffs: params.matrix as u8,
        };
        let view = DecodedFrameView::U16(&frame, frame.full_window());
        let (end_x, end_y) = crate::aperture_end(file, id, width, height)?;
        let mut image: Image<S> = frame_view_to_rgba_sized_with_transfer(
            &view, params, transfer, end_x, end_y, 1, None, false,
        );
        attach_alpha(&mut image, entries, planes)?;
        return Ok(image);
    }

    if let Some(mono) = entries.iter().find(|entry| entry.role == Role::Mono) {
        let mut image = mono_image::<S>(width, height, mono.bit_depth, planes, Role::Mono);
        attach_alpha(&mut image, entries, planes)?;
        return Ok(image);
    }

    Err(unsupported("without an image component"))
}

fn mono_image<S: Sample>(
    width: u32,
    height: u32,
    bit_depth: u16,
    planes: &[Option<Plane>; 12],
    role: Role,
) -> Image<S> {
    let depth = S::depth(bit_depth as u8);
    let max = ((1u32 << depth) - 1) as u16;
    let mut image = Image::filled_samples(width, height, depth, [S::default(); 4]);
    for y in 0..height {
        for x in 0..width {
            let i = (y as usize * width as usize + x as usize) * 4;
            let value = scale(plane_sample(planes, role, x, y), bit_depth, depth, max);
            image.data[i] = value;
            image.data[i + 1] = value;
            image.data[i + 2] = value;
            image.data[i + 3] = S::from_u16(max);
        }
    }
    image
}

fn attach_alpha<S: Sample>(
    image: &mut Image<S>,
    entries: &[Entry],
    planes: &[Option<Plane>; 12],
) -> Result<(), Error> {
    let Some(entry) = entry_of(entries, Role::Alpha).ok() else {
        return Ok(());
    };
    let Some(plane) = &planes[Role::Alpha.plane().unwrap()] else {
        return Ok(());
    };
    if plane.width < image.width || plane.height < image.height {
        return Err(Error::Unsupported(
            "alpha plane smaller than the image".into(),
        ));
    }
    let depth = image.bit_depth;
    let max = image.max_value();
    for y in 0..image.height {
        for x in 0..image.width {
            let i = (y as usize * image.width as usize + x as usize) * 4 + 3;
            image.data[i] = scale(plane.get(x, y), entry.bit_depth, depth, max);
        }
    }
    image.has_alpha = true;
    Ok(())
}

fn entry_of(entries: &[Entry], role: Role) -> Result<&Entry, Error> {
    entries
        .iter()
        .find(|entry| entry.role == role)
        .ok_or(Error::Invalid("missing uncompressed component"))
}

fn plane_sample(planes: &[Option<Plane>; 12], role: Role, x: u32, y: u32) -> u16 {
    planes[role.plane().unwrap()]
        .as_ref()
        .map_or(0, |plane| plane.get(x, y))
}

fn scale<S: Sample>(value: u16, source_depth: u16, target_depth: u8, max: u16) -> S {
    if u8::try_from(source_depth) == Ok(target_depth) {
        return S::from_u16(value);
    }
    let source_max = (1u32 << source_depth) - 1;
    let target_max = u32::from(max);
    let scaled = (u32::from(value) * target_max + source_max / 2) / source_max;
    S::from_u16(scaled as u16)
}

fn rescale_plane(plane: &mut Plane, source_depth: u16, target_depth: u16) {
    if source_depth == target_depth {
        return;
    }
    let source_max = (1u32 << source_depth) - 1;
    let target_max = (1u32 << target_depth) - 1;
    for value in &mut plane.data {
        *value = ((u32::from(*value) * target_max + source_max / 2) / source_max) as u16;
    }
}

fn color_params_and_transfer(
    file: &HeifFile<'_>,
    id: ItemId,
) -> Result<(ColorParams, Option<u16>), Error> {
    Ok(file
        .item_properties(id)?
        .find_map(|property| match property {
            Property::Color(ColorInfo::Nclx {
                transfer,
                matrix,
                full_range,
                ..
            }) => Some((
                ColorParams {
                    matrix: *matrix,
                    full_range: *full_range,
                },
                Some(*transfer),
            )),
            _ => None,
        })
        .unwrap_or((
            ColorParams {
                matrix: 2,
                full_range: true,
            },
            None,
        )))
}

#[cfg(all(test, feature = "unci-compression"))]
mod tests {
    use super::Bounded;
    use std::io::Write as _;

    #[test]
    fn the_first_byte_over_the_limit_is_refused() {
        let mut out = Bounded::new(4);
        out.write_all(&[1, 2, 3]).unwrap();
        out.write_all(&[4]).unwrap();
        assert!(!out.full);
        out.write_all(&[5]).unwrap_err();
        assert!(out.full);
        assert_eq!(out.bytes, [1, 2, 3, 4]);
    }
}
