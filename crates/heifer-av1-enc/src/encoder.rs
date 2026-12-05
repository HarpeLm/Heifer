//! Still picture encoding: planes in, an AV1 sequence header and key frame out.

use heifer_av1_dec::predict::Plane;

use crate::Error;
use crate::headers::{FrameParams, Sequence, Tiling, frame_obu, level_idx};
use crate::tile::{FrameState, TileEncoder};
use crate::transform::Forward;

/// Chroma format of the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ChromaFormat {
    /// Luma only.
    Monochrome,
    /// Chroma at half width and half height (profile 0).
    #[default]
    Yuv420,
    /// Chroma at full resolution (profile 1).
    Yuv444,
}

impl ChromaFormat {
    /// Horizontal and vertical chroma subsampling.
    const fn subsampling(self) -> (bool, bool) {
        match self {
            Self::Monochrome | Self::Yuv420 => (true, true),
            Self::Yuv444 => (false, false),
        }
    }

    /// `seq_profile`: 1 (High) for 4:4:4, else 0 (Main).
    const fn profile(self) -> u8 {
        match self {
            Self::Yuv444 => 1,
            Self::Monochrome | Self::Yuv420 => 0,
        }
    }
}

/// The samples of a picture, row by row without padding. Chroma planes are
/// `(width + ss_x) >> ss_x` samples wide and `(height + ss_y) >> ss_y` high.
#[derive(Debug, Clone, Copy)]
pub struct Planes<'a> {
    /// Luma (or the only plane of a monochrome picture).
    pub y: &'a [u16],
    /// Cb and Cr; `None` for [`ChromaFormat::Monochrome`].
    pub chroma: Option<(&'a [u16], &'a [u16])>,
    /// Bits per sample: 8 or 10.
    pub bit_depth: u8,
}

/// Encoder settings.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct EncoderConfig {
    /// Quantizer index, from 1 (best quality) to 255 (smallest files).
    pub base_q_idx: u8,
    /// Chroma format of the planes.
    pub chroma_format: ChromaFormat,
    /// Full range samples (`color_range`), instead of studio range.
    pub full_range: bool,
    /// Colour primaries, transfer characteristics and matrix coefficients (ITU-T H.273) written
    /// in the sequence header; `(2, 2, 2)` writes none.
    pub colour: (u8, u8, u8),
    /// `chroma_sample_position` of 4:2:0 pictures: 0 = unknown, 1 = vertical (left, between
    /// two rows), 2 = colocated (on the top-left luma sample).
    pub chroma_sample_position: u8,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            base_q_idx: 80,
            chroma_format: ChromaFormat::Yuv420,
            full_range: false,
            colour: (2, 2, 2),
            chroma_sample_position: 0,
        }
    }
}

impl EncoderConfig {
    /// Sets [`base_q_idx`](Self::base_q_idx).
    #[must_use]
    pub const fn with_base_q_idx(mut self, base_q_idx: u8) -> Self {
        self.base_q_idx = base_q_idx;
        self
    }

    /// Sets [`chroma_format`](Self::chroma_format).
    #[must_use]
    pub const fn with_chroma_format(mut self, chroma_format: ChromaFormat) -> Self {
        self.chroma_format = chroma_format;
        self
    }

    /// Sets [`full_range`](Self::full_range).
    #[must_use]
    pub const fn with_full_range(mut self, full_range: bool) -> Self {
        self.full_range = full_range;
        self
    }

    /// Sets [`colour`](Self::colour).
    #[must_use]
    pub const fn with_colour(mut self, colour: (u8, u8, u8)) -> Self {
        self.colour = colour;
        self
    }

    /// Sets [`chroma_sample_position`](Self::chroma_sample_position).
    #[must_use]
    pub const fn with_chroma_sample_position(mut self, position: u8) -> Self {
        self.chroma_sample_position = position;
        self
    }
}

/// An encoded picture.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct EncodedImage {
    /// The sequence header OBU, for the `configOBUs` of an `av1C` box.
    pub sequence_header: Vec<u8>,
    /// The picture's OBUs: the sequence header, then the frame.
    pub data: Vec<u8>,
    /// `seq_profile`: 0 = Main, 1 = High, 2 = Professional.
    pub profile: u8,
    /// `seq_level_idx` (31: no level limits).
    pub level_idx: u8,
    /// Bits per sample.
    pub bit_depth: u8,
    /// Whether the picture has luma only.
    pub monochrome: bool,
    /// Horizontal chroma subsampling.
    pub subsampling_x: bool,
    /// Vertical chroma subsampling.
    pub subsampling_y: bool,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The decoded picture: Y, then U and V, as [`Planes`] lays them out.
    #[cfg(test)]
    pub(crate) reconstruction: Vec<Vec<u16>>,
}

/// Encodes a still picture as an AV1 key frame with a reduced still picture header.
pub fn encode_image(
    width: u32,
    height: u32,
    planes: Planes<'_>,
    config: &EncoderConfig,
) -> Result<EncodedImage, Error> {
    encode_tiled(width, height, planes, config, 1)
}

/// [`encode_image`] with about `tiles` tiles, more when the picture needs them.
pub(crate) fn encode_tiled(
    width: u32,
    height: u32,
    planes: Planes<'_>,
    config: &EncoderConfig,
    tiles: usize,
) -> Result<EncodedImage, Error> {
    if width == 0 || height == 0 || width > 65536 || height > 65536 {
        return Err(Error::InvalidInput("picture size must be 1 to 65536"));
    }
    let bit_depth = planes.bit_depth;
    if config.chroma_sample_position > 2 {
        return Err(Error::InvalidInput("chroma_sample_position must be 0 to 2"));
    }
    if bit_depth != 8 && bit_depth != 10 {
        return Err(Error::Unsupported("bit depth other than 8 or 10"));
    }
    let monochrome = config.chroma_format == ChromaFormat::Monochrome;
    let (sub_x, sub_y) = config.chroma_format.subsampling();
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (
        (w + usize::from(sub_x)) >> u8::from(sub_x),
        (h + usize::from(sub_y)) >> u8::from(sub_y),
    );
    let mut inputs = vec![(planes.y, w, h)];
    match (planes.chroma, monochrome) {
        (None, true) => {}
        (Some((u, v)), false) => inputs.extend([(u, cw, ch), (v, cw, ch)]),
        _ => {
            return Err(Error::InvalidInput(
                "chroma planes do not match the chroma format",
            ));
        }
    }
    let max = (1u16 << bit_depth) - 1;
    for &(p, pw, ph) in &inputs {
        if p.len() != pw * ph {
            return Err(Error::InvalidInput(
                "plane size does not match the picture size",
            ));
        }
        if p.iter().any(|&s| s > max) {
            return Err(Error::InvalidInput(
                "sample larger than the bit depth allows",
            ));
        }
    }
    let seq = Sequence {
        profile: config.chroma_format.profile(),
        level_idx: level_idx(width, height),
        width,
        height,
        bit_depth,
        monochrome,
        sub_x,
        sub_y,
        colour: config.colour,
        full_range: config.full_range,
        chroma_sample_position: config.chroma_sample_position,
        enable_intra_edge_filter: false,
    };
    let (mi_cols, mi_rows) = seq.mi_size();
    let mi_stride = mi_cols.next_multiple_of(32);
    let rows = mi_rows.next_multiple_of(32);
    let (sx, sy) = (usize::from(sub_x), usize::from(sub_y));
    let plane = |p: usize| {
        let (sx, sy) = if p > 0 { (sx, sy) } else { (0, 0) };
        let stride = (mi_stride * 4) >> sx;
        Plane {
            data: vec![0; stride * ((rows * 4) >> sy)],
            stride,
            x0: 0,
            y0: 0,
        }
    };
    let source = inputs
        .iter()
        .enumerate()
        .map(|(i, &(samples, pw, ph))| {
            let mut p = plane(i);
            let rows = p.data.len() / p.stride;
            for y in 0..rows {
                let src = &samples[y.min(ph - 1) * pw..][..pw];
                let row = &mut p.data[y * p.stride..][..p.stride];
                row[..pw].copy_from_slice(src);
                row[pw..].fill(src[pw - 1]);
            }
            p
        })
        .collect();
    let base_q_idx = config.base_q_idx.max(1);
    let mut f = FrameState {
        mi_rows,
        mi_cols,
        mi_stride,
        sub_x: sx,
        sub_y: sy,
        num_planes: inputs.len(),
        bit_depth: u32::from(bit_depth),
        base_q_idx,
        reduced_tx_set: true,
        edge_filter: seq.enable_intra_edge_filter,
        source,
        planes: (0..inputs.len()).map(plane).collect(),
        mi_sizes: vec![0; mi_stride * rows],
        y_modes: vec![0; mi_stride * rows],
        uv_modes: vec![0; mi_stride * rows],
        skips: vec![false; mi_stride * rows],
        block_size: 6, // BLOCK_16X16
    };
    let tiling = Tiling::new(mi_cols, mi_rows, tiles);
    let mut fwd = Forward::new(u32::from(bit_depth));
    let mut tiles = Vec::with_capacity(tiling.count());
    for r in tiling.row_starts.windows(2) {
        for c in tiling.col_starts.windows(2) {
            tiles.push(TileEncoder::new(&mut f, &mut fwd, (r[0], r[1]), (c[0], c[1])).encode());
        }
    }
    let params = FrameParams {
        base_q_idx,
        loop_filter: [0; 4],
        loop_filter_sharpness: 0,
        tx_mode_select: false,
        reduced_tx_set: f.reduced_tx_set,
    };
    let sequence_header = seq.obu();
    let mut data = sequence_header.clone();
    data.extend(frame_obu(&seq, &tiling, &params, &tiles));
    #[cfg(test)]
    let reconstruction = f
        .planes
        .iter()
        .zip(&inputs)
        .map(|(p, &(_, pw, ph))| {
            (0..ph)
                .flat_map(|y| p.data[y * p.stride..][..pw].iter().copied())
                .collect()
        })
        .collect();
    Ok(EncodedImage {
        sequence_header,
        data,
        profile: seq.profile,
        level_idx: seq.level_idx,
        bit_depth,
        monochrome,
        subsampling_x: sub_x,
        subsampling_y: sub_y,
        width,
        height,
        #[cfg(test)]
        reconstruction,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(image: &EncodedImage) -> heifer_av1_dec::Picture {
        let frames = heifer_av1_dec::frames(&image.data, &image.sequence_header).unwrap();
        assert_eq!(frames.len(), 1);
        heifer_av1_dec::decode_frame(&frames[0]).unwrap()
    }

    fn gradient(w: usize, h: usize, seed: u32) -> Vec<u16> {
        (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let v = (x * 3 + y * 2) as u32 + (x as u32 * y as u32 * seed) % 37;
                (v % 256) as u16
            })
            .collect()
    }

    #[test]
    fn decoder_reproduces_the_reconstruction() {
        use ChromaFormat::{Monochrome, Yuv420, Yuv444};
        // (width, height, bit depth, chroma format, tiles wanted).
        let cases = [
            (64usize, 64usize, 8, Yuv420, 1),
            (65, 33, 8, Yuv420, 1),
            (8, 8, 10, Yuv420, 1),
            (130, 70, 10, Yuv420, 1),
            (1, 1, 8, Monochrome, 1),
            (77, 45, 8, Monochrome, 1),
            (200, 130, 8, Yuv420, 4),
            (300, 70, 10, Yuv420, 3),
            (4160, 16, 8, Yuv420, 1), // 65 superblocks wide: two tile columns needed
            (1, 1, 8, Yuv444, 1),
            (77, 45, 8, Yuv444, 1),
            (130, 70, 10, Yuv444, 1),
            (200, 130, 8, Yuv444, 4),
        ];
        for (w, h, bit_depth, format, tiles) in cases {
            let monochrome = format == Monochrome;
            for q in [1u8, 40, 120, 255] {
                let (cw, ch) = if format == Yuv444 {
                    (w, h)
                } else {
                    (w.div_ceil(2), h.div_ceil(2))
                };
                let scale = |p: Vec<u16>| -> Vec<u16> {
                    p.into_iter().map(|v| v << (bit_depth - 8)).collect()
                };
                let y = scale(gradient(w, h, 7));
                let u = scale(gradient(cw, ch, 3));
                let v = scale(gradient(cw, ch, 5));
                let planes = Planes {
                    y: &y,
                    chroma: (!monochrome).then_some((&u[..], &v[..])),
                    bit_depth,
                };
                let config = EncoderConfig::default()
                    .with_base_q_idx(q)
                    .with_chroma_format(format);
                let image = encode_tiled(w as u32, h as u32, planes, &config, tiles).unwrap();
                let frames = heifer_av1_dec::frames(&image.data, &image.sequence_header).unwrap();
                let header = &frames[0].header.tile_info;
                if tiles > 1 || w > 4096 {
                    assert!(header.cols * header.rows > 1, "{w}x{h}: one tile");
                }
                let picture = decode(&image);
                assert_eq!(picture.planes, image.reconstruction, "{w}x{h} q {q}");
            }
        }
    }
}
