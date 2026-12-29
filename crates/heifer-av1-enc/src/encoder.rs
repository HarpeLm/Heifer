//! Still picture encoding: planes in, an AV1 sequence header and key frame out.

use std::sync::{Arc, Mutex};

use heifer_av1_dec::decode::filter::run as run_jobs;
use heifer_av1_dec::predict::{Plane, Sample};

use crate::Error;
use crate::filters;
use crate::headers::{
    FrameParams, Sequence, Tiling, frame_obu, level_idx, relative_dist_7, show_existing_frame_obu,
};
use crate::inter::{
    ALTREF_FRAME, BWDREF_FRAME, GOLDEN_FRAME, LAST_FRAME, LAST2_FRAME, NONE, REF_UNWRITTEN,
    RefBuffer,
};
use crate::intrabc::Repeats;
use crate::palette::is_screen_content;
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
    // Declared after Slow so the existing variants keep their discriminants.
    /// Medium with every transform type on photos too: about 20% slower, files about 2% smaller.
    Thorough,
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
    encode_internal(
        width,
        height,
        planes,
        config,
        tiles,
        true,
        &FrameCodingPlan::intra(0),
    )
    .map(|(img, _)| img)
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
    encode_internal(
        width,
        height,
        planes,
        config,
        tiles,
        false,
        &FrameCodingPlan::intra(0),
    )
    .map(|(img, _)| img)
}

#[derive(Clone)]
struct FrameCodingPlan {
    is_inter_frame: bool,
    show_frame: bool,
    order_hint: u8,
    refresh_frame_flags: u8,
    ref_frame_idx: [u8; 7],
    ref_order_hints: [u8; 8],
    ref_frames_buf: [Option<Arc<RefBuffer>>; 8],
    active_single_refs: Vec<i8>,
    active_comp_pairs: Vec<[i8; 2]>,
    reference_select: bool,
    q_offset: u8,
}

impl FrameCodingPlan {
    fn intra(order_hint: u8) -> Self {
        Self {
            is_inter_frame: false,
            show_frame: true,
            order_hint,
            refresh_frame_flags: 0xFF,
            ref_frame_idx: [0; 7],
            ref_order_hints: [0; 8],
            ref_frames_buf: Default::default(),
            active_single_refs: Vec::new(),
            active_comp_pairs: Vec::new(),
            reference_select: false,
            q_offset: 0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn from_slots(
        dpb: &[Option<Arc<RefBuffer>>; 8],
        dpb_hints: &[u8; 8],
        order_hint: u8,
        show_frame: bool,
        refresh_frame_flags: u8,
        ref_frame_idx: [u8; 7],
        active_single_refs: Vec<i8>,
        active_comp_pairs: Vec<[i8; 2]>,
        reference_select: bool,
        q_offset: u8,
    ) -> Self {
        let mut ref_order_hints = [0u8; 8];
        let mut ref_frames_buf: [Option<Arc<RefBuffer>>; 8] = Default::default();
        for (i, &slot) in ref_frame_idx.iter().enumerate() {
            let s = usize::from(slot & 7);
            ref_order_hints[i + 1] = dpb_hints[s];
            ref_frames_buf[i + 1] = dpb[s].clone();
        }
        Self {
            is_inter_frame: true,
            show_frame,
            order_hint,
            refresh_frame_flags,
            ref_frame_idx,
            ref_order_hints,
            ref_frames_buf,
            active_single_refs,
            active_comp_pairs,
            reference_select,
            q_offset,
        }
    }
}

/// Stateful AV1 video/image-sequence encoder supporting keyframes, multi-reference P-frames, and
/// hierarchical B-frame mini-GOP pyramids.
pub struct SequenceEncoder {
    width: u32,
    height: u32,
    config: EncoderConfig,
    keyframe_interval: usize,
    frame_index: usize,
    dpb: [Option<Arc<RefBuffer>>; 8],
    dpb_order_hints: [u8; 8],
    last_slot: u8,
    golden_slot: u8,
    golden_order_hint: u8,
    alt_slot_toggle: bool,
    sequence_header: Vec<u8>,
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
            dpb: Default::default(),
            dpb_order_hints: [0; 8],
            last_slot: 0,
            golden_slot: 0,
            golden_order_hint: 0,
            alt_slot_toggle: false,
            sequence_header: Vec::new(),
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

    /// Encodes a slice of frames in presentation order using hierarchical B-frame mini-GOP pyramids
    /// (`show_frame = false` anchors + `show_existing_frame` OBUs) when lossy multi-frame inter
    /// coding is active, or falls back to [`encode_frame`](Self::encode_frame) per frame otherwise.
    pub fn encode_gop(&mut self, frames: &[Planes<'_>]) -> Result<Vec<EncodedImage>, Error> {
        if frames.is_empty() {
            return Ok(Vec::new());
        }
        let tiles = auto_tiles(self.width, self.height, &self.config);
        if self.keyframe_interval == 1 || self.config.base_q_idx == 0 || frames.len() <= 2 {
            return frames
                .iter()
                .map(|&p| self.encode_frame_with_tiles(p, tiles))
                .collect();
        }

        let threads = self.config.effective_threads();
        let leaf_cfg = {
            let mut c = self.config;
            if threads > 1 {
                c.threads = (threads / 2).max(1);
            }
            c
        };
        let leaf_tiles = auto_tiles(self.width, self.height, &leaf_cfg);
        let q = self.config.base_q_idx;
        let q_anchor = (q / 10).min(3);
        let q_mid = (q / 6).clamp(3, 8);
        let q_mid2 = (q / 5).clamp(4, 10);
        let q_leaf = (q / 4).clamp(5, 12);

        let mut out = Vec::with_capacity(frames.len());
        let mut pos = 0usize;
        while pos < frames.len() {
            let is_kf = self.frame_index.is_multiple_of(self.keyframe_interval)
                || self.dpb[usize::from(self.last_slot)].is_none();
            if is_kf {
                out.push(self.encode_frame_with_tiles(frames[pos], tiles)?);
                pos += 1;
                continue;
            }
            let rem = frames.len() - pos;
            let until_kf = self.keyframe_interval - (self.frame_index % self.keyframe_interval);
            let avail = rem.min(until_kf);
            let step = if avail >= 8 { 8 } else { avail.min(4) };
            if step == 1 {
                let leaf_q = if rem == 1 || until_kf == 1 {
                    q_leaf
                } else {
                    q_mid
                };
                out.push(self.encode_frame_with_q(frames[pos], tiles, leaf_q)?);
                pos += 1;
                continue;
            }

            let alt_slot = if self.last_slot == 1 { 2u8 } else { 1u8 };
            self.alt_slot_toggle = !self.alt_slot_toggle;
            let bwd_slot = 3u8;
            let prev_anchor = self.last_slot;
            let golden_slot = self.golden_slot;

            if step == 8 {
                let oh1 = (self.frame_index & 0x7F) as u8;
                let oh2 = ((self.frame_index + 1) & 0x7F) as u8;
                let oh3 = ((self.frame_index + 2) & 0x7F) as u8;
                let oh4 = ((self.frame_index + 3) & 0x7F) as u8;
                let oh5 = ((self.frame_index + 4) & 0x7F) as u8;
                let oh6 = ((self.frame_index + 5) & 0x7F) as u8;
                let oh7 = ((self.frame_index + 6) & 0x7F) as u8;
                let oh8 = ((self.frame_index + 7) & 0x7F) as u8;
                let (s2, s4, s6, s8) = (4u8, 3u8, 5u8, alt_slot);

                // 1. Right anchor f8 (hidden, stored in s8).
                let mut ref_idx_8 = [prev_anchor; 7];
                ref_idx_8[GOLDEN_FRAME as usize - 1] = golden_slot;
                let mut single_8 = vec![LAST_FRAME];
                if golden_slot != prev_anchor {
                    single_8.push(GOLDEN_FRAME);
                }
                let plan8 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh8,
                    false,
                    1u8 << s8,
                    ref_idx_8,
                    single_8,
                    Vec::new(),
                    false,
                    q_anchor,
                );
                let (img8, ref8) = encode_internal(
                    self.width,
                    self.height,
                    frames[pos + 7],
                    &self.config,
                    tiles,
                    false,
                    &plan8,
                )?;
                self.dpb[usize::from(s8)] = Some(Arc::new(ref8));
                self.dpb_order_hints[usize::from(s8)] = oh8;

                // 2. Center B-anchor f4 (hidden, stored in s4), predicting from prev_anchor and s8.
                let mut ref_idx_4 = [prev_anchor; 7];
                ref_idx_4[ALTREF_FRAME as usize - 1] = s8;
                ref_idx_4[GOLDEN_FRAME as usize - 1] = golden_slot;
                let plan4 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh4,
                    false,
                    1u8 << s4,
                    ref_idx_4,
                    vec![LAST_FRAME, ALTREF_FRAME],
                    vec![[LAST_FRAME, ALTREF_FRAME]],
                    true,
                    q_mid,
                );
                let (img4, ref4) = encode_internal(
                    self.width,
                    self.height,
                    frames[pos + 3],
                    &self.config,
                    tiles,
                    false,
                    &plan4,
                )?;
                self.dpb[usize::from(s4)] = Some(Arc::new(ref4));
                self.dpb_order_hints[usize::from(s4)] = oh4;

                // 3. Mid B-frames f2 (s2) and f6 (s6), independent once s4 and s8 exist.
                let mut ref_idx_2 = [prev_anchor; 7];
                ref_idx_2[BWDREF_FRAME as usize - 1] = s4;
                ref_idx_2[ALTREF_FRAME as usize - 1] = s8;
                ref_idx_2[GOLDEN_FRAME as usize - 1] = golden_slot;
                let plan2 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh2,
                    false,
                    1u8 << s2,
                    ref_idx_2,
                    vec![LAST_FRAME, BWDREF_FRAME, ALTREF_FRAME],
                    vec![[LAST_FRAME, BWDREF_FRAME], [LAST_FRAME, ALTREF_FRAME]],
                    true,
                    q_mid2,
                );
                let mut ref_idx_6 = [s4; 7];
                ref_idx_6[LAST2_FRAME as usize - 1] = prev_anchor;
                ref_idx_6[ALTREF_FRAME as usize - 1] = s8;
                ref_idx_6[GOLDEN_FRAME as usize - 1] = golden_slot;
                let plan6 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh6,
                    false,
                    1u8 << s6,
                    ref_idx_6,
                    vec![LAST_FRAME, ALTREF_FRAME],
                    vec![[LAST_FRAME, ALTREF_FRAME]],
                    true,
                    q_mid2,
                );
                let ((img2, ref2), (img6, ref6)) = encode_pair_with_refs(
                    self.width,
                    self.height,
                    frames[pos + 1],
                    &plan2,
                    frames[pos + 5],
                    &plan6,
                    &leaf_cfg,
                    leaf_tiles,
                    threads,
                )?;
                self.dpb[usize::from(s2)] = Some(Arc::new(ref2));
                self.dpb_order_hints[usize::from(s2)] = oh2;
                self.dpb[usize::from(s6)] = Some(Arc::new(ref6));
                self.dpb_order_hints[usize::from(s6)] = oh6;

                // 4. Leaf B-frames f1, f3, f5, f7 (shown).
                let mut ref_idx_1 = [prev_anchor; 7];
                ref_idx_1[BWDREF_FRAME as usize - 1] = s2;
                ref_idx_1[ALTREF_FRAME as usize - 1] = s4;
                ref_idx_1[GOLDEN_FRAME as usize - 1] = golden_slot;
                let plan1 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh1,
                    true,
                    0,
                    ref_idx_1,
                    vec![LAST_FRAME, BWDREF_FRAME, ALTREF_FRAME],
                    vec![[LAST_FRAME, BWDREF_FRAME], [LAST_FRAME, ALTREF_FRAME]],
                    true,
                    q_leaf,
                );
                let mut ref_idx_3 = [s2; 7];
                ref_idx_3[LAST2_FRAME as usize - 1] = prev_anchor;
                ref_idx_3[BWDREF_FRAME as usize - 1] = s4;
                ref_idx_3[ALTREF_FRAME as usize - 1] = s8;
                ref_idx_3[GOLDEN_FRAME as usize - 1] = golden_slot;
                let plan3 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh3,
                    true,
                    0,
                    ref_idx_3,
                    vec![LAST_FRAME, BWDREF_FRAME, ALTREF_FRAME],
                    vec![[LAST_FRAME, BWDREF_FRAME], [LAST_FRAME, ALTREF_FRAME]],
                    true,
                    q_leaf,
                );
                let mut ref_idx_5 = [s4; 7];
                ref_idx_5[LAST2_FRAME as usize - 1] = prev_anchor;
                ref_idx_5[BWDREF_FRAME as usize - 1] = s6;
                ref_idx_5[ALTREF_FRAME as usize - 1] = s8;
                ref_idx_5[GOLDEN_FRAME as usize - 1] = golden_slot;
                let plan5 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh5,
                    true,
                    0,
                    ref_idx_5,
                    vec![LAST_FRAME, BWDREF_FRAME, ALTREF_FRAME],
                    vec![[LAST_FRAME, BWDREF_FRAME], [LAST_FRAME, ALTREF_FRAME]],
                    true,
                    q_leaf,
                );
                let mut ref_idx_7 = [s6; 7];
                ref_idx_7[LAST2_FRAME as usize - 1] = s4;
                ref_idx_7[ALTREF_FRAME as usize - 1] = s8;
                ref_idx_7[GOLDEN_FRAME as usize - 1] = golden_slot;
                let plan7 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh7,
                    true,
                    0,
                    ref_idx_7,
                    vec![LAST_FRAME, ALTREF_FRAME],
                    vec![[LAST_FRAME, ALTREF_FRAME]],
                    true,
                    q_leaf,
                );
                let (img1, img3) = encode_leaf_pair(
                    self.width,
                    self.height,
                    frames[pos],
                    &plan1,
                    frames[pos + 2],
                    &plan3,
                    &leaf_cfg,
                    leaf_tiles,
                    threads,
                )?;
                let (img5, img7) = encode_leaf_pair(
                    self.width,
                    self.height,
                    frames[pos + 4],
                    &plan5,
                    frames[pos + 6],
                    &plan7,
                    &leaf_cfg,
                    leaf_tiles,
                    threads,
                )?;

                let seq_hdr = if self.sequence_header.is_empty() {
                    img8.sequence_header.clone()
                } else {
                    self.sequence_header.clone()
                };
                out.push(pack_tu_sample(
                    &[&img8.frame_data, &img4.frame_data, &img2.frame_data],
                    img1,
                ));
                out.push(show_existing_image(s2, &img2, &seq_hdr));
                out.push(img3);
                out.push(show_existing_image(s4, &img4, &seq_hdr));
                out.push(pack_tu_sample(&[&img6.frame_data], img5));
                out.push(show_existing_image(s6, &img6, &seq_hdr));
                out.push(img7);
                out.push(show_existing_image(s8, &img8, &seq_hdr));

                self.last_slot = s8;
                if (oh8.wrapping_sub(self.golden_order_hint) & 0x7F) >= 56 {
                    self.golden_slot = s8;
                    self.golden_order_hint = oh8;
                }
                self.frame_index += step;
                pos += step;
            } else if step == 4 {
                let oh1 = (self.frame_index & 0x7F) as u8;
                let oh2 = ((self.frame_index + 1) & 0x7F) as u8;
                let oh3 = ((self.frame_index + 2) & 0x7F) as u8;
                let oh4 = ((self.frame_index + 3) & 0x7F) as u8;

                // 1. Anchor f4 (hidden, stored in alt_slot).
                let mut ref_idx4 = [prev_anchor; 7];
                ref_idx4[GOLDEN_FRAME as usize - 1] = golden_slot;
                let (single4, pairs4, ref_sel4) = if golden_slot != prev_anchor {
                    (
                        vec![LAST_FRAME, GOLDEN_FRAME],
                        vec![[LAST_FRAME, GOLDEN_FRAME]],
                        true,
                    )
                } else {
                    (vec![LAST_FRAME], Vec::new(), false)
                };
                let plan4 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh4,
                    false,
                    1u8 << alt_slot,
                    ref_idx4,
                    single4,
                    pairs4,
                    ref_sel4,
                    q_anchor,
                );
                let (img4, ref4) = encode_internal(
                    self.width,
                    self.height,
                    frames[pos + 3],
                    &self.config,
                    tiles,
                    false,
                    &plan4,
                )?;
                self.dpb[usize::from(alt_slot)] = Some(Arc::new(ref4));
                self.dpb_order_hints[usize::from(alt_slot)] = oh4;

                // 2. Mid frame f2 (hidden, stored in bwd_slot).
                let mut ref_idx2 = [prev_anchor; 7];
                ref_idx2[GOLDEN_FRAME as usize - 1] = golden_slot;
                ref_idx2[ALTREF_FRAME as usize - 1] = alt_slot;
                let mut single2 = vec![LAST_FRAME, ALTREF_FRAME];
                if golden_slot != prev_anchor {
                    single2.push(GOLDEN_FRAME);
                }
                let plan2 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh2,
                    false,
                    1u8 << bwd_slot,
                    ref_idx2,
                    single2,
                    vec![[LAST_FRAME, ALTREF_FRAME]],
                    true,
                    q_mid,
                );
                let (img2, ref2) = encode_internal(
                    self.width,
                    self.height,
                    frames[pos + 1],
                    &self.config,
                    tiles,
                    false,
                    &plan2,
                )?;
                self.dpb[usize::from(bwd_slot)] = Some(Arc::new(ref2));
                self.dpb_order_hints[usize::from(bwd_slot)] = oh2;

                // 3. Leaf frames f1 and f3 (non-referenced, shown) in parallel.
                let mut ref_idx1 = [prev_anchor; 7];
                ref_idx1[GOLDEN_FRAME as usize - 1] = golden_slot;
                ref_idx1[BWDREF_FRAME as usize - 1] = bwd_slot;
                ref_idx1[ALTREF_FRAME as usize - 1] = alt_slot;
                let plan1 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh1,
                    true,
                    0,
                    ref_idx1,
                    vec![LAST_FRAME, BWDREF_FRAME, ALTREF_FRAME],
                    vec![[LAST_FRAME, BWDREF_FRAME], [LAST_FRAME, ALTREF_FRAME]],
                    true,
                    q_leaf,
                );
                let mut ref_idx3 = [bwd_slot; 7];
                ref_idx3[GOLDEN_FRAME as usize - 1] = golden_slot;
                ref_idx3[ALTREF_FRAME as usize - 1] = alt_slot;
                let plan3 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    oh3,
                    true,
                    0,
                    ref_idx3,
                    vec![LAST_FRAME, ALTREF_FRAME],
                    vec![[LAST_FRAME, ALTREF_FRAME]],
                    true,
                    q_leaf,
                );
                let (img1, img3) = encode_leaf_pair(
                    self.width,
                    self.height,
                    frames[pos],
                    &plan1,
                    frames[pos + 2],
                    &plan3,
                    &leaf_cfg,
                    leaf_tiles,
                    threads,
                )?;

                let seq_hdr = if self.sequence_header.is_empty() {
                    img4.sequence_header.clone()
                } else {
                    self.sequence_header.clone()
                };
                out.push(pack_tu_sample(&[&img4.frame_data, &img2.frame_data], img1));
                out.push(show_existing_image(bwd_slot, &img2, &seq_hdr));
                out.push(img3);
                out.push(show_existing_image(alt_slot, &img4, &seq_hdr));

                self.last_slot = alt_slot;
                if (oh4.wrapping_sub(self.golden_order_hint) & 0x7F) >= 56 {
                    self.golden_slot = alt_slot;
                    self.golden_order_hint = oh4;
                }
                self.frame_index += 4;
                pos += 4;
            } else {
                // Tail mini-GOP of length 2 or 3: last frame is hidden alt_slot anchor,
                // preceding frame(s) are leaf B-frames referencing [prev_anchor, alt_slot].
                let anchor_idx = step - 1;
                let anchor_oh = ((self.frame_index + anchor_idx) & 0x7F) as u8;
                let mut ref_idx_a = [prev_anchor; 7];
                ref_idx_a[GOLDEN_FRAME as usize - 1] = golden_slot;
                let (single_a, pairs_a, ref_sel_a) = if golden_slot != prev_anchor {
                    (
                        vec![LAST_FRAME, GOLDEN_FRAME],
                        vec![[LAST_FRAME, GOLDEN_FRAME]],
                        true,
                    )
                } else {
                    (vec![LAST_FRAME], Vec::new(), false)
                };
                let plan_a = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    anchor_oh,
                    false,
                    1u8 << alt_slot,
                    ref_idx_a,
                    single_a,
                    pairs_a,
                    ref_sel_a,
                    q_anchor,
                );
                let (img_a, ref_a) = encode_internal(
                    self.width,
                    self.height,
                    frames[pos + anchor_idx],
                    &self.config,
                    tiles,
                    false,
                    &plan_a,
                )?;
                self.dpb[usize::from(alt_slot)] = Some(Arc::new(ref_a));
                self.dpb_order_hints[usize::from(alt_slot)] = anchor_oh;

                let mut ref_idx_l = [prev_anchor; 7];
                ref_idx_l[GOLDEN_FRAME as usize - 1] = golden_slot;
                ref_idx_l[ALTREF_FRAME as usize - 1] = alt_slot;
                let plan_b0 = FrameCodingPlan::from_slots(
                    &self.dpb,
                    &self.dpb_order_hints,
                    (self.frame_index & 0x7F) as u8,
                    true,
                    0,
                    ref_idx_l,
                    vec![LAST_FRAME, ALTREF_FRAME],
                    vec![[LAST_FRAME, ALTREF_FRAME]],
                    true,
                    q_leaf,
                );
                let seq_hdr = if self.sequence_header.is_empty() {
                    img_a.sequence_header.clone()
                } else {
                    self.sequence_header.clone()
                };
                if step == 2 {
                    let (img0, _) = encode_internal(
                        self.width,
                        self.height,
                        frames[pos],
                        &self.config,
                        tiles,
                        false,
                        &plan_b0,
                    )?;
                    out.push(pack_tu_sample(&[&img_a.frame_data], img0));
                } else {
                    let plan_b1 = FrameCodingPlan::from_slots(
                        &self.dpb,
                        &self.dpb_order_hints,
                        ((self.frame_index + 1) & 0x7F) as u8,
                        true,
                        0,
                        ref_idx_l,
                        vec![LAST_FRAME, ALTREF_FRAME],
                        vec![[LAST_FRAME, ALTREF_FRAME]],
                        true,
                        q_leaf,
                    );
                    let (img0, img1) = encode_leaf_pair(
                        self.width,
                        self.height,
                        frames[pos],
                        &plan_b0,
                        frames[pos + 1],
                        &plan_b1,
                        &leaf_cfg,
                        leaf_tiles,
                        threads,
                    )?;
                    out.push(pack_tu_sample(&[&img_a.frame_data], img0));
                    out.push(img1);
                }
                out.push(show_existing_image(alt_slot, &img_a, &seq_hdr));

                self.last_slot = alt_slot;
                if (anchor_oh.wrapping_sub(self.golden_order_hint) & 0x7F) >= 56 {
                    self.golden_slot = alt_slot;
                    self.golden_order_hint = anchor_oh;
                }
                self.frame_index += step;
                pos += step;
            }
        }
        Ok(out)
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
        self.encode_frame_with_q(planes, tiles, 0)
    }

    /// Computes variance-based adaptive quantization (VAQ) segmentation for a still frame:
    /// 8 segments per 16×16 block (`ln(var + 1)`), lowering `q_idx` on smooth regions and raising it
    /// on busy high-variance regions.
    fn build_vaq_segmentation<S: Sample>(
        luma: &Plane<S>,
        w: usize,
        h: usize,
        bit_depth: u8,
        base_q_idx: u8,
    ) -> (Option<[i8; 8]>, Arc<[u8]>, usize) {
        let shift = bit_depth.saturating_sub(8);
        let bw = w.div_ceil(16);
        let bh = h.div_ceil(16);
        let mut energies = vec![0.0f64; bw * bh];
        let mut sum_e = 0.0f64;
        let mut count = 0usize;
        for by in 0..bh {
            let y0 = by * 16;
            let y1 = (y0 + 16).min(h);
            for bx in 0..bw {
                let x0 = bx * 16;
                let x1 = (x0 + 16).min(w);
                let mut sum = 0u64;
                let mut sum_sq = 0u64;
                let mut n = 0u64;
                for y in y0..y1 {
                    let row = &luma.data[luma.idx(x0, y)..][..(x1 - x0)];
                    for &px in row {
                        let v = u64::from((px.to_i32() >> shift).max(0) as u32);
                        sum += v;
                        sum_sq += v * v;
                        n += 1;
                    }
                }
                if n > 0 {
                    let var = ((sum_sq * n - sum * sum) as f64) / ((n * n) as f64);
                    let e = (var + 1.0).ln();
                    energies[by * bw + bx] = e;
                    sum_e += e;
                    count += 1;
                }
            }
        }
        if count == 0 {
            return (None, Arc::from([]), 0);
        }
        let avg = sum_e / (count as f64);
        let seg_map: Vec<u8> = energies
            .into_iter()
            .map(|e| ((1.2 * (e - avg) + 3.5).round() as i32).clamp(0, 7) as u8)
            .collect();
        let max_d = (i32::from(base_q_idx) / 4).clamp(6, 22);
        let base_table = [-100i32, -65, -35, -15, 15, 35, 65, 100];
        let q = i32::from(base_q_idx);
        let deltas: [i8; 8] = std::array::from_fn(|i| {
            let raw = (base_table[i] * max_d + if base_table[i] >= 0 { 50 } else { -50 }) / 100;
            let clamped_q = (q + raw).clamp(1, 255);
            (clamped_q - q).clamp(-127, 127) as i8
        });
        (Some(deltas), Arc::from(seg_map), bw)
    }

    fn encode_frame_with_q(
        &mut self,
        planes: Planes<'_>,
        tiles: usize,
        inter_q_offset: u8,
    ) -> Result<EncodedImage, Error> {
        let oh = (self.frame_index & 0x7F) as u8;
        let is_kf = self.frame_index.is_multiple_of(self.keyframe_interval)
            || self.dpb[usize::from(self.last_slot)].is_none();
        if is_kf {
            let plan = FrameCodingPlan::intra(oh);
            let (img, next_ref) = encode_internal(
                self.width,
                self.height,
                planes,
                &self.config,
                tiles,
                false,
                &plan,
            )?;
            let arc = Arc::new(next_ref);
            for slot in 0..8 {
                self.dpb[slot] = Some(Arc::clone(&arc));
                self.dpb_order_hints[slot] = oh;
            }
            self.last_slot = 0;
            self.golden_slot = 0;
            self.golden_order_hint = oh;
            self.alt_slot_toggle = false;
            self.sequence_header = img.sequence_header.clone();
            self.frame_index += 1;
            Ok(img)
        } else {
            let next_slot = if self.last_slot == 1 { 2u8 } else { 1u8 };
            let mut ref_idx = [self.last_slot; 7];
            ref_idx[GOLDEN_FRAME as usize - 1] = self.golden_slot;
            let mut single = vec![LAST_FRAME];
            if self.golden_slot != self.last_slot {
                single.push(GOLDEN_FRAME);
            }
            let plan = FrameCodingPlan::from_slots(
                &self.dpb,
                &self.dpb_order_hints,
                oh,
                true,
                1u8 << next_slot,
                ref_idx,
                single,
                Vec::new(),
                false,
                inter_q_offset,
            );
            let (img, next_ref) = encode_internal(
                self.width,
                self.height,
                planes,
                &self.config,
                tiles,
                false,
                &plan,
            )?;
            self.dpb[usize::from(next_slot)] = Some(Arc::new(next_ref));
            self.dpb_order_hints[usize::from(next_slot)] = oh;
            self.last_slot = next_slot;
            if (oh.wrapping_sub(self.golden_order_hint) & 0x7F) >= 56 {
                self.golden_slot = next_slot;
                self.golden_order_hint = oh;
            }
            self.frame_index += 1;
            Ok(img)
        }
    }
}

type CodedRef = (EncodedImage, RefBuffer);

#[allow(clippy::too_many_arguments)]
fn encode_pair_with_refs(
    width: u32,
    height: u32,
    planes_a: Planes<'_>,
    plan_a: &FrameCodingPlan,
    planes_b: Planes<'_>,
    plan_b: &FrameCodingPlan,
    leaf_cfg: &EncoderConfig,
    leaf_tiles: usize,
    threads: usize,
) -> Result<(CodedRef, CodedRef), Error> {
    if threads >= 2 && !cfg!(target_arch = "wasm32") {
        let (ra, rb) = std::thread::scope(|s| {
            let ha = s.spawn(|| {
                encode_internal(width, height, planes_a, leaf_cfg, leaf_tiles, false, plan_a)
            });
            let hb = s.spawn(|| {
                encode_internal(width, height, planes_b, leaf_cfg, leaf_tiles, false, plan_b)
            });
            (
                ha.join().expect("leaf thread panicked"),
                hb.join().expect("leaf thread panicked"),
            )
        });
        Ok((ra?, rb?))
    } else {
        let a = encode_internal(width, height, planes_a, leaf_cfg, leaf_tiles, false, plan_a)?;
        let b = encode_internal(width, height, planes_b, leaf_cfg, leaf_tiles, false, plan_b)?;
        Ok((a, b))
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_leaf_pair(
    width: u32,
    height: u32,
    planes_a: Planes<'_>,
    plan_a: &FrameCodingPlan,
    planes_b: Planes<'_>,
    plan_b: &FrameCodingPlan,
    leaf_cfg: &EncoderConfig,
    leaf_tiles: usize,
    threads: usize,
) -> Result<(EncodedImage, EncodedImage), Error> {
    let ((a, _), (b, _)) = encode_pair_with_refs(
        width, height, planes_a, plan_a, planes_b, plan_b, leaf_cfg, leaf_tiles, threads,
    )?;
    Ok((a, b))
}

fn pack_tu_sample(prefix_obus: &[&[u8]], mut shown: EncodedImage) -> EncodedImage {
    let total: usize = prefix_obus.iter().map(|b| b.len()).sum::<usize>() + shown.frame_data.len();
    let mut combined = Vec::with_capacity(total);
    for obus in prefix_obus {
        combined.extend_from_slice(obus);
    }
    combined.extend_from_slice(&shown.frame_data);
    shown.frame_data = combined.clone();
    shown.data = combined;
    shown
}

fn show_existing_image(slot: u8, hidden: &EncodedImage, sequence_header: &[u8]) -> EncodedImage {
    let frame_data = show_existing_frame_obu(slot);
    EncodedImage {
        sequence_header: sequence_header.to_vec(),
        data: frame_data.clone(),
        frame_data,
        profile: hidden.profile,
        level_idx: hidden.level_idx,
        bit_depth: hidden.bit_depth,
        monochrome: hidden.monochrome,
        subsampling_x: hidden.subsampling_x,
        subsampling_y: hidden.subsampling_y,
        width: hidden.width,
        height: hidden.height,
        is_keyframe: false,
        #[cfg(test)]
        reconstruction: hidden.reconstruction.clone(),
    }
}

fn auto_tiles(width: u32, height: u32, config: &EncoderConfig) -> usize {
    let threads = config.effective_threads();
    if threads <= 1 || width < 384 || height < 256 {
        1
    } else {
        let max_cols = (width as usize / 192).max(1);
        let max_rows = (height as usize / 192).max(1);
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
    encode_internal(
        width,
        height,
        planes,
        config,
        tiles,
        true,
        &FrameCodingPlan::intra(0),
    )
    .map(|(img, _)| img)
}

fn encode_internal(
    width: u32,
    height: u32,
    planes: Planes<'_>,
    config: &EncoderConfig,
    tiles: usize,
    still_picture: bool,
    plan: &FrameCodingPlan,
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
    if bit_depth == 8 {
        encode_internal_typed::<u8>(
            width,
            height,
            &inputs,
            config,
            tiles,
            still_picture,
            plan,
            monochrome,
            sub_x,
            sub_y,
            bit_depth,
        )
    } else {
        encode_internal_typed::<u16>(
            width,
            height,
            &inputs,
            config,
            tiles,
            still_picture,
            plan,
            monochrome,
            sub_x,
            sub_y,
            bit_depth,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_internal_typed<S: Sample>(
    width: u32,
    height: u32,
    inputs: &[(&[u16], usize, usize)],
    config: &EncoderConfig,
    tiles: usize,
    still_picture: bool,
    plan: &FrameCodingPlan,
    monochrome: bool,
    sub_x: bool,
    sub_y: bool,
    bit_depth: u8,
) -> Result<(EncodedImage, RefBuffer), Error> {
    let (w, h) = (width as usize, height as usize);
    // Thorough codes like Medium with a wider search of transforms.
    let thorough = config.speed == SpeedPreset::Thorough;
    let speed = if thorough {
        SpeedPreset::Medium
    } else {
        config.speed
    };
    let base_q_idx = if config.base_q_idx == 0 {
        0
    } else {
        config.base_q_idx.saturating_add(plan.q_offset)
    };
    let lossless = base_q_idx == 0;
    let is_inter_frame = !still_picture && plan.is_inter_frame;
    let ref_frame_sign_bias: [bool; 8] = std::array::from_fn(|i| {
        i >= 1 && is_inter_frame && relative_dist_7(plan.ref_order_hints[i], plan.order_hint) > 0
    });
    let enable_cdef = !lossless;
    let enable_restoration = !lossless && speed == SpeedPreset::Slow;
    let tx_mode_select = !lossless && matches!(speed, SpeedPreset::Medium | SpeedPreset::Slow);
    let enable_filter_intra = speed == SpeedPreset::Slow;
    let skip_mode_frames = if plan.reference_select && is_inter_frame {
        crate::headers::skip_mode_frames(&plan.ref_order_hints, plan.order_hint)
    } else {
        None
    };
    let (primary_ref_frame, init_cdf) = if is_inter_frame {
        if let Some(cdf) = plan.ref_frames_buf[1]
            .as_ref()
            .and_then(|r| r.cdf.as_deref())
        {
            (0u8, Some(cdf))
        } else {
            (7u8, None)
        }
    } else {
        (7u8, None)
    };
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
        enable_jnt_comp: !still_picture,
    };
    let (mi_cols, mi_rows) = seq.mi_size();
    crate::progress::begin(
        crate::progress::Stage::Analysis,
        mi_cols.div_ceil(16) * mi_rows.div_ceil(16),
    );
    let mi_stride = mi_cols.next_multiple_of(32);
    let rows = mi_rows.next_multiple_of(32);
    let (sx, sy) = (usize::from(sub_x), usize::from(sub_y));
    let plane = |p: usize| {
        let (sx, sy) = if p > 0 { (sx, sy) } else { (0, 0) };
        let stride = (mi_stride * 4) >> sx;
        Plane {
            data: vec![S::ZERO; stride * ((rows * 4) >> sy)],
            stride,
            x0: 0,
            y0: 0,
        }
    };
    let source_planes: Vec<Plane<S>> = inputs
        .iter()
        .enumerate()
        .map(|(i, &(samples, pw, ph))| {
            let mut p = plane(i);
            let rows = p.data.len() / p.stride;
            for y in 0..rows {
                let src = &samples[y.min(ph - 1) * pw..][..pw];
                let row = &mut p.data[y * p.stride..][..p.stride];
                for (d, &s) in row[..pw].iter_mut().zip(src) {
                    *d = S::from_u16(s);
                }
                row[pw..].fill(S::from_u16(src[pw - 1]));
            }
            p
        })
        .collect();
    let source: Arc<[Plane<S>]> = Arc::from(source_planes);
    let threads = config.effective_threads();
    let mi_len = mi_stride * rows;
    let mut global_mv_hints = [[0i32; 2]; 8];
    if is_inter_frame {
        let gm_disp = match speed {
            SpeedPreset::Fast => 64,
            SpeedPreset::Medium | SpeedPreset::Thorough => 128,
            SpeedPreset::Slow => 160,
        };
        for &rf in &plan.active_single_refs {
            if let Some(ref_buf) = plan.ref_frames_buf[rf as usize].as_deref() {
                global_mv_hints[rf as usize] =
                    crate::inter::estimate_global_mv(&source[0], ref_buf, gm_disp);
            }
        }
    }
    let enable_jnt_comp = seq.enable_jnt_comp && is_inter_frame;
    let screen_content =
        !is_inter_frame && is_screen_content(&source[0], (w, h), u32::from(bit_depth));
    // Few blocks of graphics have coefficients: with every type, icons are 4% smaller for 3% more
    // work, but photos 2% smaller for 20% more.
    let every_tx_type = match speed {
        SpeedPreset::Fast => false,
        SpeedPreset::Medium => thorough || screen_content,
        SpeedPreset::Thorough | SpeedPreset::Slow => true,
    };
    let reduced_tx_set = !every_tx_type || is_inter_frame;
    let quick = still_picture && !lossless && config.speed == SpeedPreset::Medium;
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
    let repeats = screen_content
        .then(|| Repeats::new(&source[0], w, h))
        .filter(|r| lossless || r.worth_it(&source[0], &tile_bounds, u32::from(bit_depth)))
        .map(Arc::new);
    let has_vectors = is_inter_frame || repeats.is_some();
    let (seg_q_deltas, seg_map, seg_map_stride) =
        if still_picture && !lossless && base_q_idx > 1 && w * h > 64 * 64 {
            SequenceEncoder::build_vaq_segmentation(&source[0], w, h, bit_depth, base_q_idx)
        } else {
            (None, Arc::from([]), 0)
        };
    let qmatrix = if !lossless && base_q_idx >= 80 && speed != SpeedPreset::Fast {
        let qm_y = (13 - i32::from(base_q_idx - 80) / 15).clamp(10, 12) as u8;
        let qm_uv = (qm_y + 2).min(14);
        Some([qm_y, qm_uv])
    } else {
        None
    };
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
        qmatrix,
        seg_q_deltas,
        seg_map: Arc::clone(&seg_map),
        seg_map_stride,
        tx_mode_select,
        reduced_tx_set,
        edge_filter: seq.enable_intra_edge_filter,
        filter_intra: seq.enable_filter_intra,
        screen_content,
        repeats: repeats.clone(),
        speed,
        quick,
        every_tx_type,
        is_inter_frame,
        reference_select: plan.reference_select && is_inter_frame,
        skip_mode_frames,
        enable_jnt_comp,
        order_hint: plan.order_hint,
        ref_order_hints: plan.ref_order_hints,
        ref_frame_sign_bias,
        ref_frames_buf: plan.ref_frames_buf.clone(),
        active_single_refs: plan.active_single_refs.clone(),
        active_comp_pairs: plan.active_comp_pairs.clone(),
        global_mv_hints,
        source: Arc::clone(&source),
        planes: (0..inputs.len()).map(plane).collect(),
        mi_sizes: vec![0; mi_len],
        y_modes: vec![0; mi_len],
        uv_modes: vec![0; mi_len],
        skips: vec![false; mi_len],
        skip_modes: vec![false; if is_inter_frame { mi_len } else { 0 }],
        is_inters: vec![false; if has_vectors { mi_len } else { 0 }],
        ref_frames: vec![[REF_UNWRITTEN, NONE]; if has_vectors { mi_len } else { 0 }],
        mvs: vec![[[0; 2]; 2]; if has_vectors { mi_len } else { 0 }],
        compound_idxs: vec![1; if enable_jnt_comp { mi_len } else { 0 }],
        tx_sizes: vec![0; mi_len],
        tx_types: vec![0; mi_len],
        lf_tx_sizes: std::array::from_fn(|_| vec![0; mi_len]),
    };
    let analyzed: Vec<AnalyzedTile> = if tile_bounds.len() <= 1 || threads <= 1 {
        let mut fwd = Forward::new();
        tile_bounds
            .iter()
            .map(|&(r0, r1, c0, c1)| {
                TileEncoder::new(&mut f, &mut fwd, (r0, r1), (c0, c1), init_cdf).analyze()
            })
            .collect()
    } else {
        let num_planes = inputs.len();
        type TileResultSlot<S> = Mutex<Option<(FrameState<S>, AnalyzedTile)>>;
        let results: Vec<TileResultSlot<S>> =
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
                        data: vec![S::ZERO; stride * height_p],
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
                qmatrix,
                seg_q_deltas,
                seg_map: Arc::clone(&seg_map),
                seg_map_stride,
                tx_mode_select,
                reduced_tx_set,
                edge_filter: seq.enable_intra_edge_filter,
                filter_intra: seq.enable_filter_intra,
                screen_content,
                repeats: repeats.clone(),
                speed,
                quick,
                every_tx_type,
                is_inter_frame,
                reference_select: plan.reference_select && is_inter_frame,
                skip_mode_frames,
                enable_jnt_comp,
                order_hint: plan.order_hint,
                ref_order_hints: plan.ref_order_hints,
                ref_frame_sign_bias,
                ref_frames_buf: plan.ref_frames_buf.clone(),
                active_single_refs: plan.active_single_refs.clone(),
                active_comp_pairs: plan.active_comp_pairs.clone(),
                global_mv_hints,
                source: Arc::clone(&source),
                planes: t_planes,
                mi_sizes: vec![0; t_len],
                y_modes: vec![0; t_len],
                uv_modes: vec![0; t_len],
                skips: vec![false; t_len],
                skip_modes: vec![false; if is_inter_frame { t_len } else { 0 }],
                is_inters: vec![false; if has_vectors { t_len } else { 0 }],
                ref_frames: vec![[REF_UNWRITTEN, NONE]; if has_vectors { t_len } else { 0 }],
                mvs: vec![[[0; 2]; 2]; if has_vectors { t_len } else { 0 }],
                compound_idxs: vec![1; if enable_jnt_comp { t_len } else { 0 }],
                tx_sizes: vec![0; t_len],
                tx_types: vec![0; t_len],
                lf_tx_sizes: std::array::from_fn(|_| vec![0; t_len]),
            };
            let mut fwd = Forward::new();
            let analyzed =
                TileEncoder::new(&mut tile_f, &mut fwd, (r0, r1), (c0, c1), init_cdf).analyze();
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
                if has_vectors {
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
    // Pictures with block copies are not filtered.
    let filter_res = if !lossless && repeats.is_none() {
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
            speed,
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
    crate::progress::begin(
        crate::progress::Stage::Write,
        mi_cols.div_ceil(16) * mi_rows.div_ceil(16),
    );
    let (tiles, tile0_cdf): (Vec<Vec<u8>>, Option<Box<heifer_av1_dec::cdf_tables::Cdfs>>) =
        if analyzed.len() <= 1 || threads <= 1 {
            let mut first_cdf = None;
            let mut tile_bytes = Vec::with_capacity(analyzed.len());
            for (idx, tile) in analyzed.iter().enumerate() {
                let mut es = EmitState::for_tile(
                    &f,
                    tile.row_start,
                    tile.row_end,
                    tile.col_start,
                    tile.col_end,
                );
                let (bytes, cdf) = emit_tile(
                    tile,
                    &mut es,
                    cdef_bits,
                    &filter_res.cdef_idx,
                    filter_res.cdef_stride,
                    filter_res.restoration,
                    &filter_res.lr_units,
                    init_cdf,
                );
                if idx == 0 {
                    first_cdf = Some(cdf);
                }
                tile_bytes.push(bytes);
            }
            (tile_bytes, first_cdf)
        } else {
            let out: Vec<Mutex<Vec<u8>>> = (0..analyzed.len())
                .map(|_| Mutex::new(Vec::new()))
                .collect();
            let first_cdf = Mutex::new(None);
            let f_ref = &f;
            let fr_ref = &filter_res;
            let out_ref = &out;
            let cdf_ref = &first_cdf;
            let jobs: Vec<(usize, &AnalyzedTile)> = analyzed.iter().enumerate().collect();
            run_jobs(jobs, threads, |(idx, tile)| {
                let mut es = EmitState::for_tile(
                    f_ref,
                    tile.row_start,
                    tile.row_end,
                    tile.col_start,
                    tile.col_end,
                );
                let (bytes, cdf) = emit_tile(
                    tile,
                    &mut es,
                    cdef_bits,
                    &fr_ref.cdef_idx,
                    fr_ref.cdef_stride,
                    fr_ref.restoration,
                    &fr_ref.lr_units,
                    init_cdf,
                );
                if idx == 0 {
                    *cdf_ref.lock().unwrap_or_else(|e| e.into_inner()) = Some(cdf);
                }
                *out_ref[idx].lock().unwrap_or_else(|e| e.into_inner()) = bytes;
            });
            let tile_bytes = out
                .into_iter()
                .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()))
                .collect();
            let cdf = first_cdf.into_inner().unwrap_or_else(|e| e.into_inner());
            (tile_bytes, cdf)
        };

    let params = FrameParams {
        is_inter_frame,
        show_frame: plan.show_frame || still_picture,
        screen_content,
        block_copy: repeats.is_some(),
        order_hint: if still_picture { 0 } else { plan.order_hint },
        primary_ref_frame,
        disable_frame_end_update_cdf: still_picture,
        refresh_frame_flags: plan.refresh_frame_flags,
        ref_frame_idx: plan.ref_frame_idx,
        ref_order_hints: plan.ref_order_hints,
        reference_select: plan.reference_select && is_inter_frame,
        skip_mode_present: skip_mode_frames.is_some(),
        base_q_idx,
        qmatrix,
        seg_q_deltas,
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
    let mut next_ref = RefBuffer::from_planes(&f.planes, w, h, sx, sy, u32::from(bit_depth));
    next_ref.cdf = tile0_cdf.map(|mut c| {
        c.clear_counters();
        c
    });
    #[cfg(test)]
    let reconstruction = f
        .planes
        .iter()
        .zip(inputs)
        .map(|(p, &(_, pw, ph))| {
            (0..ph)
                .flat_map(|y| p.data[y * p.stride..][..pw].iter().map(|s| s.to_u16()))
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

    /// A drawing: every 16 by 16 block has 1 to 9 colors of its own, from few or from all values.
    fn drawing(w: usize, h: usize, seed: u32) -> Vec<u16> {
        let random = |v: usize| {
            let v = (v as u32 ^ seed << 24).wrapping_mul(0x9E37_79B1);
            (v ^ v >> 15).wrapping_mul(0x85EB_CA77) >> 16
        };
        (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let block = y / 16 * 1000 + x / 16;
                // Wider and wider strokes to the right.
                let stroke = random(y * w + x / (1 + x / 64)) % (1 + block as u32 % 9);
                let color = random(block * 16 + stroke as usize) % 256;
                (if block % 2 == 0 { color } else { color & 0xC0 }) as u16
            })
            .collect()
    }

    /// A drawing where the same 41 rows come back, each time 3 samples further to the right.
    fn repeated(w: usize, h: usize, seed: u32) -> Vec<u16> {
        let rows = drawing(w, 41, seed);
        let from = |x: usize, y: usize| y % 41 * w + (x + w - y / 41 * 3 % w) % w;
        (0..w * h).map(|i| rows[from(i % w, i / w)]).collect()
    }

    #[test]
    fn decoder_reproduces_the_reconstruction() {
        for picture in [gradient, drawing, repeated] {
            check_reconstruction(picture);
        }
    }

    fn check_reconstruction(picture_of: fn(usize, usize, u32) -> Vec<u16>) {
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
            (64, 320, 8, Yuv420, 2), // Slow: several rows of restoration units
            (100, 200, 12, Yuv420, 1),
            (72, 200, 8, Yuv444, 1),
        ];
        for (i, &(w, h, bit_depth, format, tiles)) in cases.iter().enumerate() {
            let monochrome = format == Monochrome;
            for q in [0u8, 1, 40, 120, 255] {
                if q == 0 && format == Yuv422 {
                    continue; // AV1 lossless uses 4:4:4, 4:2:0, or monochrome.
                }
                let speed = [
                    SpeedPreset::Fast,
                    SpeedPreset::Medium,
                    SpeedPreset::Slow,
                    SpeedPreset::Thorough,
                ][(i + usize::from(q) % 7) % 4];
                let (cw, ch) = match format {
                    Yuv444 => (w, h),
                    Yuv422 => (w.div_ceil(2), h),
                    Yuv420 | Monochrome => (w.div_ceil(2), h.div_ceil(2)),
                };
                let scale = |p: Vec<u16>| -> Vec<u16> {
                    p.into_iter().map(|v| v << (bit_depth - 8)).collect()
                };
                let y = scale(picture_of(w, h, 7));
                let u = scale(picture_of(cw, ch, 3));
                let v = scale(picture_of(cw, ch, 5));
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
    fn palettes_shrink_drawings() {
        // Random dots of 2 colors: a bit per sample at best, which only palettes come close to.
        let y: Vec<u16> = drawing(128, 128, 1)
            .into_iter()
            .enumerate()
            .map(|(i, v)| if (v + i as u16 / 3) & 1 == 0 { 40 } else { 200 })
            .collect();
        for speed in [SpeedPreset::Fast, SpeedPreset::Medium, SpeedPreset::Slow] {
            let config = EncoderConfig::default()
                .with_base_q_idx(0)
                .with_chroma_format(ChromaFormat::Monochrome)
                .with_speed(speed);
            let planes = Planes {
                y: &y,
                chroma: None,
                bit_depth: 8,
            };
            let image = encode_image(128, 128, planes, &config).unwrap();
            assert_eq!(decode(&image).planes[0], y);
            let size = image.data.len();
            assert!(size < 128 * 128 / 8 * 5 / 4, "{speed:?}: {size} bytes");
        }
    }

    #[test]
    fn copies_shrink_repeats() {
        let size = |h: usize, q: u8, speed: SpeedPreset| {
            let config = EncoderConfig::default()
                .with_base_q_idx(q)
                .with_chroma_format(ChromaFormat::Monochrome)
                .with_speed(speed);
            let y = repeated(128, h, 1);
            let planes = Planes {
                y: &y,
                chroma: None,
                bit_depth: 8,
            };
            let image = encode_image(128, h as u32, planes, &config).unwrap();
            image.data.len()
        };
        for speed in [SpeedPreset::Fast, SpeedPreset::Medium, SpeedPreset::Slow] {
            for q in [0, 60] {
                // The rows after the first superblocks are copies: 4 times more, but not twice
                // as large.
                let (part, all) = (size(128, q, speed), size(512, q, speed));
                assert!(all < part * 2, "{speed:?} q {q}: {part}, then {all} bytes");
            }
        }
    }

    /// Luma copied from 41 rows above takes 4:2:0 chroma from between two rows. In sequences, the
    /// next frames start from the probabilities that the copies of the key frame leave.
    #[test]
    fn copies_by_odd_vectors_match_the_decoder() {
        let (w, h) = (128, 200);
        let (y, u, v) = (
            repeated(w, h, 1),
            gradient(w / 2, h / 2, 3),
            gradient(w / 2, h / 2, 5),
        );
        let planes = Planes {
            y: &y,
            chroma: Some((&u, &v)),
            bit_depth: 8,
        };
        for q in [0, 60] {
            let config = EncoderConfig::default().with_base_q_idx(q);
            let mut encoder = SequenceEncoder::new(w as u32, h as u32, config);
            let mut decoder = heifer_av1_dec::Decoder::new();
            let mut parser = None;
            for t in 0..3 {
                let frame = encoder.encode_frame(planes).unwrap();
                let parser = parser.get_or_insert_with(|| {
                    heifer_av1_dec::FrameParser::from_config(&frame.sequence_header).unwrap()
                });
                let frames = parser.parse(&frame.frame_data).unwrap();
                let picture = decoder.decode(&frames[0]).unwrap().unwrap();
                assert!(picture.planes == frame.reconstruction, "q {q}, frame {t}");
            }
        }
    }

    /// Chroma predicted from luma reads the area of the transforms chosen, not of the last tried.
    #[test]
    fn chroma_follows_the_chosen_luma_at_the_edges() {
        let y: Vec<u16> = gradient(19, 144, 1).iter().map(|v| v * 4).collect();
        let u: Vec<u16> = gradient(10, 144, 1).iter().map(|v| v * 4).collect();
        for speed in [
            SpeedPreset::Medium,
            SpeedPreset::Thorough,
            SpeedPreset::Slow,
        ] {
            for q in [200, 232, 240, 250] {
                let planes = Planes {
                    y: &y,
                    chroma: Some((&u, &u)),
                    bit_depth: 10,
                };
                let config = EncoderConfig::default()
                    .with_base_q_idx(q)
                    .with_chroma_format(ChromaFormat::Yuv422)
                    .with_speed(speed);
                let image = encode_image(19, 144, planes, &config).unwrap();
                assert!(
                    decode(&image).planes == image.reconstruction,
                    "{speed:?} q {q}"
                );
            }
        }
    }

    /// The nearest positions of a short pattern are too near to be copied.
    #[test]
    fn copies_shrink_short_patterns() {
        let tile: Vec<u16> = (0..64).map(|i| i * i * 7 % 11 * 20).collect();
        let size = |w: usize, h: usize| {
            let y: Vec<u16> = (0..w * h)
                .map(|i| tile[i / w % 8 * 8 + i % w % 8])
                .collect();
            let planes = Planes {
                y: &y,
                chroma: None,
                bit_depth: 8,
            };
            let config = EncoderConfig::default()
                .with_base_q_idx(0)
                .with_chroma_format(ChromaFormat::Monochrome)
                .with_speed(SpeedPreset::Medium)
                .with_threads(1);
            let image = encode_image(w as u32, h as u32, planes, &config).unwrap();
            assert_eq!(decode(&image).planes[0], y);
            image.data.len()
        };
        let (part, all) = (size(512, 64), size(512, 512));
        assert!(all < part * 2, "{part}, then {all} bytes");
    }

    /// In the first superblocks, the vectors are predicted another way.
    #[test]
    fn blocks_copy_from_the_left() {
        let (w, h) = (640, 64);
        let half = drawing(320, h, 1);
        let y: Vec<u16> = (0..w * h).map(|i| half[i / w * 320 + i % 320]).collect();
        for q in [0, 60] {
            let size = |w: usize| {
                let y: Vec<u16> = y.chunks(640).flat_map(|row| &row[..w]).copied().collect();
                let planes = Planes {
                    y: &y,
                    chroma: None,
                    bit_depth: 8,
                };
                let config = EncoderConfig::default()
                    .with_base_q_idx(q)
                    .with_chroma_format(ChromaFormat::Monochrome)
                    .with_speed(SpeedPreset::Medium);
                let image = encode_image(w as u32, h as u32, planes, &config).unwrap();
                assert_eq!(decode(&image).planes, image.reconstruction, "q {q}");
                image.data.len()
            };
            let (part, all) = (size(320), size(640));
            assert!(all < part * 11 / 10, "q {q}: {part}, then {all} bytes");
        }
    }

    /// Chroma modes are tried on blocks far down a second row of tiles.
    #[test]
    fn tall_tile_rows_are_encoded() {
        let (w, h) = (64usize, 320usize);
        let (y, u, v) = (
            gradient(w, h, 7),
            gradient(w / 2, h / 2, 3),
            gradient(w / 2, h / 2, 5),
        );
        let planes = Planes {
            y: &y,
            chroma: Some((&u, &v)),
            bit_depth: 8,
        };
        for speed in [SpeedPreset::Fast, SpeedPreset::Medium] {
            let config = EncoderConfig::default().with_speed(speed);
            let image = encode_tiled(w as u32, h as u32, planes, &config, 2).unwrap();
            assert_eq!(decode(&image).planes, image.reconstruction, "{speed:?}");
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

    /// The next frames are predicted from what loop restoration left.
    #[test]
    fn restored_references_match_the_decoder() {
        let (w, h) = (64usize, 320usize);
        let config = EncoderConfig::default()
            .with_base_q_idx(120)
            .with_speed(SpeedPreset::Slow);
        let mut encoder = SequenceEncoder::new(w as u32, h as u32, config);
        let mut decoder = heifer_av1_dec::Decoder::new();
        let mut parser = None;
        for t in 0..2 {
            let (y, u, v) = (
                gradient(w, h, 7 + t),
                gradient(w / 2, h / 2, 3),
                gradient(w / 2, h / 2, 5),
            );
            let planes = Planes {
                y: &y,
                chroma: Some((&u, &v)),
                bit_depth: 8,
            };
            let image = encoder.encode_frame(planes).unwrap();
            let parser = parser.get_or_insert_with(|| {
                heifer_av1_dec::FrameParser::from_config(&image.sequence_header).unwrap()
            });
            let frames = parser.parse(&image.frame_data).unwrap();
            let picture = decoder.decode(&frames[0]).unwrap().unwrap();
            assert!(picture.planes == image.reconstruction, "frame {t}");
        }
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

    #[test]
    fn gop_pyramid_matches_decoder_bit_exact() {
        let (w, h) = (96usize, 64usize);
        let (cw, ch) = (w / 2, h / 2);
        let make_frame = |t: usize| {
            let mut y = vec![0u16; w * h];
            let mut u = vec![0u16; cw * ch];
            let mut v = vec![0u16; cw * ch];
            for row in 0..h {
                for col in 0..w {
                    let bx = 18 + t * 3;
                    let by = 14 + t * 2;
                    let sq = col.abs_diff(bx) < 12 && row.abs_diff(by) < 10;
                    y[row * w + col] = if sq {
                        220
                    } else {
                        (40 + ((col + t * 2) * 3 + (row + t) * 2) % 130) as u16
                    };
                }
            }
            for row in 0..ch {
                for col in 0..cw {
                    let val = 105 + ((col + row + t) % 32) as u16;
                    u[row * cw + col] = val;
                    v[row * cw + col] = 240 - val;
                }
            }
            (y, u, v)
        };

        for (len, speed, threads) in [
            (1usize, SpeedPreset::Fast, 1usize),
            (2, SpeedPreset::Fast, 1),
            (3, SpeedPreset::Medium, 2),
            (4, SpeedPreset::Medium, 2),
            (5, SpeedPreset::Medium, 4),
            (10, SpeedPreset::Fast, 1),
            (10, SpeedPreset::Medium, 4),
        ] {
            let raw: Vec<(Vec<u16>, Vec<u16>, Vec<u16>)> = (0..len).map(make_frame).collect();
            let planes: Vec<Planes<'_>> = raw
                .iter()
                .map(|(y, u, v)| Planes {
                    y,
                    chroma: Some((u, v)),
                    bit_depth: 8,
                })
                .collect();
            let cfg = EncoderConfig::default()
                .with_base_q_idx(70)
                .with_chroma_format(ChromaFormat::Yuv420)
                .with_speed(speed)
                .with_threads(threads);
            let encoded = SequenceEncoder::new(w as u32, h as u32, cfg)
                .with_keyframe_interval(30)
                .encode_gop(&planes)
                .unwrap();
            assert_eq!(encoded.len(), len);
            assert!(encoded[0].is_keyframe);
            assert!(encoded[1..].iter().all(|e| !e.is_keyframe));

            let mut dec = heifer_av1_dec::Decoder::new().with_max_pixels(u64::MAX);
            let mut parser =
                heifer_av1_dec::FrameParser::from_config(&encoded[0].sequence_header).unwrap();
            for (idx, enc) in encoded.iter().enumerate() {
                let parsed = parser.parse(&enc.frame_data).unwrap();
                assert!(!parsed.is_empty(), "empty sample at {idx}");
                let mut shown = None;
                for frame in parsed {
                    if let Some(pic) = dec.decode(&frame).unwrap() {
                        shown = Some(pic);
                    }
                }
                let pic = shown.unwrap_or_else(|| panic!("no shown frame in sample {idx}"));
                assert_eq!(
                    pic.planes, enc.reconstruction,
                    "bit-exact mismatch at frame {idx}/{len} ({speed:?}, {threads}T)"
                );
            }

            if len == 10 {
                let gop_bytes: usize = encoded.iter().map(|e| e.frame_data.len()).sum();
                assert!(
                    gop_bytes < encoded[0].frame_data.len() * 4,
                    "10-frame GOP pyramid ({gop_bytes}B) did not compress well vs KF ({}B)",
                    encoded[0].frame_data.len()
                );
            }
        }
    }
}
