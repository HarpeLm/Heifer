//! Still picture encoding: planes in, an AV1 sequence header and key frame out.

use std::sync::{Arc, Mutex};

use heifer_av1_dec::decode::filter::run as run_jobs;
use heifer_av1_dec::predict::Plane;

use crate::Error;
use crate::filters;
use crate::headers::{FrameParams, Sequence, Tiling, frame_obu, level_idx};
use crate::inter::{NONE, REF_UNWRITTEN, RefBuffer};
use crate::tile::{AnalyzedTile, EmitState, FrameState, TileEncoder, emit_tile};
use crate::transform::Forward;

/// Encoding speed/compression trade-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SpeedPreset {
    /// Faster encoding: coarser partitions (8×8..32×32) and key intra modes.
    Fast,
    /// Balanced speed and compression efficiency (default): 4×4..64×64, rect partitions, `tx_mode_select`, deblocking & CDEF.
    #[default]
    Medium,
    /// Thorough compression: full partitions (incl. AB & 4-way), angle deltas, filter intra, full tx set, CDEF & loop restoration.
    Slow,
}

/// Chroma format of the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ChromaFormat {
    /// Luma only.
    Monochrome,
    /// Chroma at half width and half height (profile 0 at 8/10 bits, profile 2 at 12 bits).
    #[default]
    Yuv420,
    /// Chroma at half width and full height (profile 2).
    Yuv422,
    /// Chroma at full resolution (profile 1 at 8/10 bits, profile 2 at 12 bits).
    Yuv444,
}

impl ChromaFormat {
    /// Horizontal and vertical chroma subsampling.
    const fn subsampling(self) -> (bool, bool) {
        match self {
            Self::Monochrome | Self::Yuv420 => (true, true),
            Self::Yuv422 => (true, false),
            Self::Yuv444 => (false, false),
        }
    }

    /// `seq_profile`: 2 (Professional) for 12-bit or 4:2:2, 1 (High) for 4:4:4, else 0 (Main).
    const fn profile(self, bit_depth: u8) -> u8 {
        if bit_depth == 12 || matches!(self, Self::Yuv422) {
            2
        } else {
            match self {
                Self::Yuv444 => 1,
                Self::Monochrome | Self::Yuv420 | Self::Yuv422 => 0,
            }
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
    /// Bits per sample: 8, 10 or 12.
    pub bit_depth: u8,
}

/// Encoder settings.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct EncoderConfig {
    /// Quantizer index, from 0 (lossless) or 1 (best lossy quality) to 255 (smallest files).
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
    /// Speed/compression preset.
    pub speed: SpeedPreset,
    /// Number of worker threads (`0` = automatic up to available CPU cores; always `1` on WASM).
    pub threads: usize,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            base_q_idx: 80,
            chroma_format: ChromaFormat::Yuv420,
            full_range: false,
            colour: (2, 2, 2),
            chroma_sample_position: 0,
            speed: SpeedPreset::Medium,
            threads: 0,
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

    /// Sets [`speed`](Self::speed).
    #[must_use]
    pub const fn with_speed(mut self, speed: SpeedPreset) -> Self {
        self.speed = speed;
        self
    }

    /// Sets [`threads`](Self::threads) (`0` = automatic, clamped to `1` on `wasm32`).
    #[must_use]
    pub const fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }

    fn effective_threads(&self) -> usize {
        if cfg!(target_arch = "wasm32") {
            return 1;
        }
        let available = std::thread::available_parallelism().map_or(1, usize::from);
        if self.threads == 0 {
            available
        } else {
            self.threads.min(available)
        }
    }
}

/// An encoded picture.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct EncodedImage {
    /// The sequence header OBU, for the `configOBUs` of an `av1C` box.
    pub sequence_header: Vec<u8>,
    /// The `OBU_FRAME` bytes without the sequence header (for track samples).
    pub frame_data: Vec<u8>,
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
    /// Whether this coded frame is a keyframe (sync sample / `KEY_FRAME`).
    pub is_keyframe: bool,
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
    let tiles = auto_tiles(width, height, config);
    encode_internal(width, height, planes, config, tiles, true, None).map(|(img, _)| img)
}

/// Encodes one frame of an AV1 image sequence as a shown keyframe with a non-still sequence
/// header (so `sequence_header` fits `av1C` `configOBUs` and `frame_data` fits an `av01` sample).
pub fn encode_sequence_frame(
    width: u32,
    height: u32,
    planes: Planes<'_>,
    config: &EncoderConfig,
) -> Result<EncodedImage, Error> {
    let tiles = auto_tiles(width, height, config);
    encode_internal(width, height, planes, config, tiles, false, None).map(|(img, _)| img)
}

/// Stateful AV1 video/image-sequence encoder supporting intra keyframes and single-reference P-frames.
pub struct SequenceEncoder {
    width: u32,
    height: u32,
    config: EncoderConfig,
    keyframe_interval: usize,
    frame_index: usize,
    ref_frame: Option<Arc<RefBuffer>>,
}

impl SequenceEncoder {
    /// Creates a sequence encoder for `width × height` frames with default keyframe interval (30).
    pub fn new(width: u32, height: u32, config: EncoderConfig) -> Self {
        Self {
            width,
            height,
            config,
            keyframe_interval: 30,
            frame_index: 0,
            ref_frame: None,
        }
    }

    /// Sets the number of frames per GOP (`1` = intra-only keyframes; `0` is treated as `1`).
    #[must_use]
    pub fn with_keyframe_interval(mut self, interval: usize) -> Self {
        self.keyframe_interval = interval.max(1);
        self
    }

    /// Encodes the next frame in presentation order (keyframe every `keyframe_interval`, else P-frame).
    pub fn encode_frame(&mut self, planes: Planes<'_>) -> Result<EncodedImage, Error> {
        let tiles = auto_tiles(self.width, self.height, &self.config);
        self.encode_frame_with_tiles(planes, tiles)
    }

    #[cfg(test)]
    pub(crate) fn encode_frame_tiled(
        &mut self,
        planes: Planes<'_>,
        tiles: usize,
    ) -> Result<EncodedImage, Error> {
        self.encode_frame_with_tiles(planes, tiles)
    }

    fn encode_frame_with_tiles(
        &mut self,
        planes: Planes<'_>,
        tiles: usize,
    ) -> Result<EncodedImage, Error> {
        let use_ref = if self.frame_index.is_multiple_of(self.keyframe_interval) {
            None
        } else {
            self.ref_frame.clone()
        };
        let (img, next_ref) = encode_internal(
            self.width,
            self.height,
            planes,
            &self.config,
            tiles,
            false,
            use_ref,
        )?;
        self.ref_frame = Some(Arc::new(next_ref));
        self.frame_index += 1;
        Ok(img)
    }
}

fn auto_tiles(width: u32, height: u32, config: &EncoderConfig) -> usize {
    let threads = config.effective_threads();
    if threads <= 1 || (width < 512 && height < 512) {
        1
    } else {
        let max_cols = (width as usize / 256).max(1);
        let max_rows = (height as usize / 256).max(1);
        let target = if threads >= 4 && (width >= 1024 || height >= 1024) {
            (threads * 2).min(32)
        } else {
            threads
        };
        target.min(max_cols * max_rows).max(1)
    }
}

/// [`encode_image`] with about `tiles` tiles, more when the picture needs them.
#[cfg(test)]
pub(crate) fn encode_tiled(
    width: u32,
    height: u32,
    planes: Planes<'_>,
    config: &EncoderConfig,
    tiles: usize,
) -> Result<EncodedImage, Error> {
    encode_internal(width, height, planes, config, tiles, true, None).map(|(img, _)| img)
}

fn encode_internal(
    width: u32,
    height: u32,
    planes: Planes<'_>,
    config: &EncoderConfig,
    tiles: usize,
    still_picture: bool,
    ref_frame: Option<Arc<RefBuffer>>,
) -> Result<(EncodedImage, RefBuffer), Error> {
    if width == 0 || height == 0 || width > 65536 || height > 65536 {
        return Err(Error::InvalidInput("picture size must be 1 to 65536"));
    }
    let bit_depth = planes.bit_depth;
    if config.chroma_sample_position > 2 {
        return Err(Error::InvalidInput("chroma_sample_position must be 0 to 2"));
    }
    if !matches!(bit_depth, 8 | 10 | 12) {
        return Err(Error::Unsupported("bit depth other than 8, 10 or 12"));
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
    let base_q_idx = config.base_q_idx;
    let lossless = base_q_idx == 0;
    let is_inter_frame = !still_picture && ref_frame.is_some();
    let enable_cdef = !lossless;
    let enable_restoration = !lossless && config.speed == SpeedPreset::Slow;
    let tx_mode_select = !lossless
        && !is_inter_frame
        && matches!(config.speed, SpeedPreset::Medium | SpeedPreset::Slow);
    let reduced_tx_set = config.speed != SpeedPreset::Slow || is_inter_frame;
    let enable_filter_intra = config.speed == SpeedPreset::Slow;
    let seq = Sequence {
        profile: config.chroma_format.profile(bit_depth),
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
        still_picture,
        enable_filter_intra,
        enable_intra_edge_filter: true,
        enable_cdef,
        enable_restoration,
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
    let source_planes: Vec<Plane> = inputs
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
    let source: Arc<[Plane]> = Arc::from(source_planes);
    let threads = config.effective_threads();
    let mi_len = mi_stride * rows;
    let mut f = FrameState {
        mi_rows,
        mi_cols,
        mi_stride,
        mi_row0: 0,
        mi_col0: 0,
        width: w,
        height: h,
        sub_x: sx,
        sub_y: sy,
        num_planes: inputs.len(),
        bit_depth: u32::from(bit_depth),
        base_q_idx,
        tx_mode_select,
        reduced_tx_set,
        edge_filter: seq.enable_intra_edge_filter,
        filter_intra: seq.enable_filter_intra,
        speed: config.speed,
        is_inter_frame,
        ref_frame: ref_frame.clone(),
        source: Arc::clone(&source),
        planes: (0..inputs.len()).map(plane).collect(),
        mi_sizes: vec![0; mi_len],
        y_modes: vec![0; mi_len],
        uv_modes: vec![0; mi_len],
        skips: vec![false; mi_len],
        is_inters: vec![false; if is_inter_frame { mi_len } else { 0 }],
        ref_frames: vec![[REF_UNWRITTEN, NONE]; if is_inter_frame { mi_len } else { 0 }],
        mvs: vec![[[0; 2]; 2]; if is_inter_frame { mi_len } else { 0 }],
        tx_sizes: vec![0; mi_len],
        lf_tx_sizes: std::array::from_fn(|_| vec![0; mi_len]),
    };
    let tiling = Tiling::new(mi_cols, mi_rows, tiles);
    let tile_bounds: Vec<(usize, usize, usize, usize)> = tiling
        .row_starts
        .windows(2)
        .flat_map(|r| {
            tiling
                .col_starts
                .windows(2)
                .map(move |c| (r[0], r[1], c[0], c[1]))
        })
        .collect();

    let analyzed: Vec<AnalyzedTile> = if tile_bounds.len() <= 1 || threads <= 1 {
        let mut fwd = Forward::new(u32::from(bit_depth));
        tile_bounds
            .iter()
            .map(|&(r0, r1, c0, c1)| {
                TileEncoder::new(&mut f, &mut fwd, (r0, r1), (c0, c1)).analyze()
            })
            .collect()
    } else {
        let num_planes = inputs.len();
        let results: Vec<Mutex<Option<(FrameState, AnalyzedTile)>>> =
            (0..tile_bounds.len()).map(|_| Mutex::new(None)).collect();
        let jobs: Vec<(usize, usize, usize, usize, usize)> = tile_bounds
            .iter()
            .enumerate()
            .map(|(i, &(r0, r1, c0, c1))| (i, r0, r1, c0, c1))
            .collect();
        run_jobs(jobs, threads, |(idx, r0, r1, c0, c1)| {
            let t_cols = (c1 - c0).next_multiple_of(32);
            let t_rows = (r1 - r0).next_multiple_of(32);
            let t_len = t_cols * t_rows;
            let t_planes = (0..num_planes)
                .map(|p| {
                    let (psx, psy) = if p > 0 { (sx, sy) } else { (0, 0) };
                    let stride = (t_cols * 4) >> psx;
                    let height_p = (t_rows * 4) >> psy;
                    Plane {
                        data: vec![0; stride * height_p],
                        stride,
                        x0: (c0 * 4) >> psx,
                        y0: (r0 * 4) >> psy,
                    }
                })
                .collect();
            let mut tile_f = FrameState {
                mi_rows,
                mi_cols,
                mi_stride: t_cols,
                mi_row0: r0,
                mi_col0: c0,
                width: w,
                height: h,
                sub_x: sx,
                sub_y: sy,
                num_planes,
                bit_depth: u32::from(bit_depth),
                base_q_idx,
                tx_mode_select,
                reduced_tx_set,
                edge_filter: seq.enable_intra_edge_filter,
                filter_intra: seq.enable_filter_intra,
                speed: config.speed,
                is_inter_frame,
                ref_frame: ref_frame.clone(),
                source: Arc::clone(&source),
                planes: t_planes,
                mi_sizes: vec![0; t_len],
                y_modes: vec![0; t_len],
                uv_modes: vec![0; t_len],
                skips: vec![false; t_len],
                is_inters: vec![false; if is_inter_frame { t_len } else { 0 }],
                ref_frames: vec![[REF_UNWRITTEN, NONE]; if is_inter_frame { t_len } else { 0 }],
                mvs: vec![[[0; 2]; 2]; if is_inter_frame { t_len } else { 0 }],
                tx_sizes: vec![0; t_len],
                lf_tx_sizes: std::array::from_fn(|_| vec![0; t_len]),
            };
            let mut fwd = Forward::new(u32::from(bit_depth));
            let analyzed = TileEncoder::new(&mut tile_f, &mut fwd, (r0, r1), (c0, c1)).analyze();
            *results[idx].lock().unwrap_or_else(|e| e.into_inner()) = Some((tile_f, analyzed));
        });
        let mut out = Vec::with_capacity(tile_bounds.len());
        for (slot, &(r0, r1, c0, c1)) in results.into_iter().zip(&tile_bounds) {
            let (tf, analyzed) = slot
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap();
            for p in 0..num_planes {
                let (psx, psy) = if p > 0 { (sx, sy) } else { (0, 0) };
                let x_start = (c0 * 4) >> psx;
                let y_start = (r0 * 4) >> psy;
                let pw = ((c1 - c0) * 4) >> psx;
                let ph = ((r1 - r0) * 4) >> psy;
                let dst = &mut f.planes[p];
                let src = &tf.planes[p];
                for dy in 0..ph {
                    let s_i = src.idx(x_start, y_start + dy);
                    let d_i = dst.idx(x_start, y_start + dy);
                    dst.data[d_i..][..pw].copy_from_slice(&src.data[s_i..][..pw]);
                }
                let r0_s = r0 >> psy;
                let c0_s = c0 >> psx;
                let rows_s = (r1 - r0).div_ceil(1 << psy);
                let cols_s = (c1 - c0).div_ceil(1 << psx);
                for dy in 0..rows_s {
                    let si = tf.lf_mi(p, r0_s + dy, c0_s);
                    let di = f.lf_mi(p, r0_s + dy, c0_s);
                    f.lf_tx_sizes[p][di..][..cols_s]
                        .copy_from_slice(&tf.lf_tx_sizes[p][si..][..cols_s]);
                }
            }
            let mr = r1 - r0;
            let mc = c1 - c0;
            for dy in 0..mr {
                let si = tf.mi(r0 + dy, c0);
                let di = f.mi(r0 + dy, c0);
                f.mi_sizes[di..][..mc].copy_from_slice(&tf.mi_sizes[si..][..mc]);
                f.y_modes[di..][..mc].copy_from_slice(&tf.y_modes[si..][..mc]);
                f.uv_modes[di..][..mc].copy_from_slice(&tf.uv_modes[si..][..mc]);
                f.skips[di..][..mc].copy_from_slice(&tf.skips[si..][..mc]);
                if is_inter_frame {
                    f.is_inters[di..][..mc].copy_from_slice(&tf.is_inters[si..][..mc]);
                    f.ref_frames[di..][..mc].copy_from_slice(&tf.ref_frames[si..][..mc]);
                    f.mvs[di..][..mc].copy_from_slice(&tf.mvs[si..][..mc]);
                }
                f.tx_sizes[di..][..mc].copy_from_slice(&tf.tx_sizes[si..][..mc]);
            }
            out.push(analyzed);
        }
        out
    };

    let inter_skip = if is_inter_frame {
        Some((&f.skips[..], &f.is_inters[..], &f.mi_sizes[..]))
    } else {
        None
    };
    let filter_res = if !lossless {
        filters::optimize_and_apply(
            &f.source,
            &mut f.planes,
            &f.lf_tx_sizes,
            &f.skips,
            inter_skip,
            mi_rows,
            mi_cols,
            mi_stride,
            sx,
            sy,
            u32::from(bit_depth),
            w,
            h,
            base_q_idx,
            config.speed,
            enable_cdef,
            enable_restoration,
            threads,
        )
    } else {
        filters::FilterResult {
            loop_filter: [0; 4],
            loop_filter_sharpness: 0,
            cdef: None,
            cdef_idx: Vec::new(),
            cdef_stride: mi_stride / 16,
            restoration: None,
            lr_units: [Vec::new(), Vec::new(), Vec::new()],
        }
    };

    let cdef_bits = filter_res.cdef.map_or(0, |c| c.bits);
    let tiles: Vec<Vec<u8>> = if analyzed.len() <= 1 || threads <= 1 {
        analyzed
            .iter()
            .map(|tile| {
                let mut es = EmitState::for_tile(
                    &f,
                    tile.row_start,
                    tile.row_end,
                    tile.col_start,
                    tile.col_end,
                );
                emit_tile(
                    tile,
                    &mut es,
                    cdef_bits,
                    &filter_res.cdef_idx,
                    filter_res.cdef_stride,
                    filter_res.restoration,
                    &filter_res.lr_units,
                )
            })
            .collect()
    } else {
        let out: Vec<Mutex<Vec<u8>>> = (0..analyzed.len())
            .map(|_| Mutex::new(Vec::new()))
            .collect();
        let f_ref = &f;
        let fr_ref = &filter_res;
        let out_ref = &out;
        let jobs: Vec<(usize, &AnalyzedTile)> = analyzed.iter().enumerate().collect();
        run_jobs(jobs, threads, |(idx, tile)| {
            let mut es = EmitState::for_tile(
                f_ref,
                tile.row_start,
                tile.row_end,
                tile.col_start,
                tile.col_end,
            );
            let bytes = emit_tile(
                tile,
                &mut es,
                cdef_bits,
                &fr_ref.cdef_idx,
                fr_ref.cdef_stride,
                fr_ref.restoration,
                &fr_ref.lr_units,
            );
            *out_ref[idx].lock().unwrap_or_else(|e| e.into_inner()) = bytes;
        });
        out.into_iter()
            .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()))
            .collect()
    };

    let params = FrameParams {
        is_inter_frame,
        base_q_idx,
        loop_filter: filter_res.loop_filter,
        loop_filter_sharpness: filter_res.loop_filter_sharpness,
        cdef: filter_res.cdef,
        restoration: filter_res.restoration,
        tx_mode_select,
        reduced_tx_set,
    };
    let sequence_header = seq.obu();
    let frame_data = frame_obu(&seq, &tiling, &params, &tiles);
    let mut data = Vec::with_capacity(sequence_header.len() + frame_data.len());
    data.extend_from_slice(&sequence_header);
    data.extend_from_slice(&frame_data);
    let next_ref = RefBuffer::from_planes(&f.planes, w, h, sx, sy, u32::from(bit_depth));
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
    Ok((
        EncodedImage {
            sequence_header,
            frame_data,
            data,
            profile: seq.profile,
            level_idx: seq.level_idx,
            bit_depth,
            monochrome,
            subsampling_x: sub_x,
            subsampling_y: sub_y,
            width,
            height,
            is_keyframe: !is_inter_frame,
            #[cfg(test)]
            reconstruction,
        },
        next_ref,
    ))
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
        use ChromaFormat::{Monochrome, Yuv420, Yuv422, Yuv444};
        // (width, height, bit depth, chroma format, tiles wanted).
        let cases = [
            (64usize, 64usize, 8u8, Yuv420, 1usize),
            (65, 33, 8, Yuv420, 1),
            (8, 8, 10, Yuv420, 1),
            (130, 70, 10, Yuv420, 1),
            (64, 64, 12, Yuv420, 1),
            (1, 1, 8, Monochrome, 1),
            (77, 45, 8, Monochrome, 1),
            (64, 64, 8, Yuv422, 1),
            (65, 33, 10, Yuv422, 1),
            (64, 64, 12, Yuv422, 1),
            (200, 130, 8, Yuv420, 4),
            (300, 70, 10, Yuv420, 3),
            (4160, 16, 8, Yuv420, 1), // 65 superblocks wide: two tile columns needed
            (1, 1, 8, Yuv444, 1),
            (77, 45, 8, Yuv444, 1),
            (130, 70, 12, Yuv444, 1),
            (200, 130, 8, Yuv444, 4),
        ];
        for (i, &(w, h, bit_depth, format, tiles)) in cases.iter().enumerate() {
            let monochrome = format == Monochrome;
            for q in [0u8, 1, 40, 120, 255] {
                if q == 0 && format == Yuv422 {
                    continue; // AV1 lossless uses 4:4:4, 4:2:0, or monochrome.
                }
                let speed = [SpeedPreset::Fast, SpeedPreset::Medium, SpeedPreset::Slow][i % 3];
                let (cw, ch) = match format {
                    Yuv444 => (w, h),
                    Yuv422 => (w.div_ceil(2), h),
                    Yuv420 | Monochrome => (w.div_ceil(2), h.div_ceil(2)),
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
                    .with_chroma_format(format)
                    .with_speed(speed);
                let image = encode_tiled(w as u32, h as u32, planes, &config, tiles).unwrap();
                let frames = heifer_av1_dec::frames(&image.data, &image.sequence_header).unwrap();
                let header = &frames[0].header.tile_info;
                if tiles > 1 || w > 4096 {
                    assert!(header.cols * header.rows > 1, "{w}x{h}: one tile");
                }
                let picture = decode(&image);
                assert_eq!(
                    picture.planes, image.reconstruction,
                    "{w}x{h} q {q} {bit_depth}b {format:?} {speed:?}"
                );
                if q == 0 {
                    assert_eq!(picture.planes[0], y, "{w}x{h} lossless Y");
                    if !monochrome {
                        assert_eq!(picture.planes[1], u, "{w}x{h} lossless U");
                        assert_eq!(picture.planes[2], v, "{w}x{h} lossless V");
                    }
                }
            }
        }
    }

    #[test]
    fn multi_thread_matches_single_thread() {
        let (w, h) = (320usize, 260usize);
        let y: Vec<u16> = gradient(w, h, 7);
        let u: Vec<u16> = gradient(w / 2, h / 2, 3);
        let v: Vec<u16> = gradient(w / 2, h / 2, 5);
        let planes = Planes {
            y: &y,
            chroma: Some((&u, &v)),
            bit_depth: 8,
        };
        let cfg1 = EncoderConfig::default()
            .with_base_q_idx(70)
            .with_speed(SpeedPreset::Slow)
            .with_threads(1);
        let cfg4 = EncoderConfig::default()
            .with_base_q_idx(70)
            .with_speed(SpeedPreset::Slow)
            .with_threads(4);
        let single = encode_tiled(w as u32, h as u32, planes, &cfg1, 4).unwrap();
        let multi = encode_tiled(w as u32, h as u32, planes, &cfg4, 4).unwrap();
        assert_eq!(single.data, multi.data);
        assert_eq!(single.reconstruction, multi.reconstruction);
    }

    #[test]
    fn sequence_frames_decode_via_sequence_decoder() {
        let (w, h) = (64usize, 48usize);
        let y0 = gradient(w, h, 3);
        let u0 = gradient(w / 2, h / 2, 5);
        let v0 = gradient(w / 2, h / 2, 7);
        let y1 = gradient(w, h, 11);
        let u1 = gradient(w / 2, h / 2, 13);
        let v1 = gradient(w / 2, h / 2, 17);
        let cfg = EncoderConfig::default()
            .with_base_q_idx(50)
            .with_speed(SpeedPreset::Medium);
        let f0 = encode_sequence_frame(
            w as u32,
            h as u32,
            Planes {
                y: &y0,
                chroma: Some((&u0, &v0)),
                bit_depth: 8,
            },
            &cfg,
        )
        .unwrap();
        let f1 = encode_sequence_frame(
            w as u32,
            h as u32,
            Planes {
                y: &y1,
                chroma: Some((&u1, &v1)),
                bit_depth: 8,
            },
            &cfg,
        )
        .unwrap();
        assert_eq!(f0.sequence_header, f1.sequence_header);
        let mut dec = heifer_av1_dec::Decoder::new().with_max_pixels(u64::MAX);
        let frames0 = heifer_av1_dec::frames(&f0.frame_data, &f0.sequence_header).unwrap();
        assert_eq!(frames0.len(), 1);
        let p0 = dec.decode(&frames0[0]).unwrap().unwrap();
        assert_eq!(p0.planes, f0.reconstruction);
        let frames1 = heifer_av1_dec::frames(&f1.frame_data, &f1.sequence_header).unwrap();
        assert_eq!(frames1.len(), 1);
        let p1 = dec.decode(&frames1[0]).unwrap().unwrap();
        assert_eq!(p1.planes, f1.reconstruction);
    }

    #[test]
    fn inter_sequence_matches_decoder_bit_exact() {
        use ChromaFormat::{Monochrome, Yuv420, Yuv422, Yuv444};
        let cases = [
            (
                64usize,
                48usize,
                8u8,
                Yuv420,
                60u8,
                SpeedPreset::Fast,
                1usize,
                1usize,
            ),
            (72, 54, 8, Yuv420, 50, SpeedPreset::Medium, 1, 1),
            (64, 48, 8, Yuv422, 55, SpeedPreset::Medium, 1, 1),
            (64, 48, 8, Yuv444, 65, SpeedPreset::Slow, 1, 1),
            (48, 48, 8, Monochrome, 70, SpeedPreset::Medium, 1, 1),
            (64, 48, 10, Yuv420, 50, SpeedPreset::Medium, 1, 1),
            (48, 32, 8, Yuv444, 0, SpeedPreset::Fast, 1, 1), // lossless 4:4:4 P-frames
            (544, 300, 8, Yuv420, 60, SpeedPreset::Fast, 4, 2), // multi-tile + multi-thread P-frames
        ];
        for &(w, h, bit_depth, format, q, speed, tiles, threads) in &cases {
            let monochrome = format == Monochrome;
            let (cw, ch) = match format {
                Yuv444 => (w, h),
                Yuv422 => (w.div_ceil(2), h),
                Yuv420 | Monochrome => (w.div_ceil(2), h.div_ceil(2)),
            };
            let shift = bit_depth - 8;
            let make_frame = |t: usize| {
                let is_scene_cut = t == 3;
                let (pan_x, pan_y) = if t == 2 { (4, 2) } else { (0, 0) };
                let mut y = vec![0u16; w * h];
                let mut u = vec![0u16; cw * ch];
                let mut v = vec![0u16; cw * ch];
                for row in 0..h {
                    for col in 0..w {
                        let px = col + pan_x;
                        let py = row + pan_y;
                        let base = if is_scene_cut {
                            200u16.saturating_sub(((row * 5 + col * 3) % 180) as u16)
                        } else {
                            let sq = if col.abs_diff(16 + t * 4) < 8 && row.abs_diff(16 + t * 2) < 8
                            {
                                190
                            } else {
                                40 + ((px * 3 + py * 2) % 120)
                            };
                            sq as u16
                        };
                        y[row * w + col] = base << shift;
                    }
                }
                for row in 0..ch {
                    for col in 0..cw {
                        let cval = if is_scene_cut {
                            160
                        } else {
                            100 + (((col + pan_x / 2) + (row + pan_y / 2)) % 40)
                        };
                        u[row * cw + col] = (cval as u16) << shift;
                        v[row * cw + col] = ((240 - cval) as u16) << shift;
                    }
                }
                (y, u, v)
            };

            let cfg = EncoderConfig::default()
                .with_base_q_idx(q)
                .with_chroma_format(format)
                .with_speed(speed)
                .with_threads(threads);
            let mut seq_enc =
                SequenceEncoder::new(w as u32, h as u32, cfg).with_keyframe_interval(10);
            let mut dec = heifer_av1_dec::Decoder::new().with_max_pixels(u64::MAX);
            let mut parser: Option<heifer_av1_dec::FrameParser> = None;
            let mut coded_frames: Vec<EncodedImage> = Vec::new();
            for t in 0..4usize {
                let (y, u, v) = make_frame(t);
                let planes = Planes {
                    y: &y,
                    chroma: (!monochrome).then_some((&u[..], &v[..])),
                    bit_depth,
                };
                let enc = seq_enc.encode_frame_tiled(planes, tiles).unwrap();
                assert_eq!(enc.is_keyframe, t == 0, "frame {t} keyframe flag");
                if t == 0 {
                    parser = Some(
                        heifer_av1_dec::FrameParser::from_config(&enc.sequence_header).unwrap(),
                    );
                } else {
                    assert_eq!(enc.sequence_header, coded_frames[0].sequence_header);
                }
                let parsed = parser.as_mut().unwrap().parse(&enc.frame_data).unwrap();
                assert_eq!(parsed.len(), 1);
                let pic = dec.decode(&parsed[0]).unwrap().unwrap();
                assert_eq!(
                    pic.planes, enc.reconstruction,
                    "bit-exact mismatch at frame {t} ({w}x{h} {bit_depth}b {format:?} q={q} {speed:?})"
                );
                if q == 0 {
                    assert_eq!(pic.planes[0], y);
                }
                coded_frames.push(enc);
            }

            // Static/panning P-frame (frame 1) must be meaningfully smaller than the keyframe (frame 0).
            assert!(
                coded_frames[1].frame_data.len() < coded_frames[0].frame_data.len(),
                "{w}x{h} {format:?} q={q}: P-frame ({}) not smaller than keyframe ({})",
                coded_frames[1].frame_data.len(),
                coded_frames[0].frame_data.len(),
            );
        }
    }
}
