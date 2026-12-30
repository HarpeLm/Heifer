//! Decoding of a sequence of pictures (image sequences, bursts, video): picture order count,
//! reference picture sets and the decoded picture buffer (§8.3), then each picture's slices
//! with inter prediction from the pictures kept for reference.
//!
//! [`SequenceDecoder::decode`] returns pictures in decoding order, and
//! [`SequenceDecoder::decode_in_display_order`] in display order. P and B slices are
//! supported, with short- and long-term reference pictures. Multi-view (MV-HEVC) access units
//! are decoded with [`SequenceDecoder::decode_layers`].

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::decoder::{DEFAULT_MAX_PIXELS, DecodeOptions, HashCheck};
use crate::inter::{MotionField, SliceRefs};
use crate::nal::{NalUnit, NalUnitType, is_read, split_annex_b};
use crate::params::{HrdParameters, ParameterSets, Sps, TimingInfo, VpsExtension};
use crate::recon::{Frame, Reconstructor};
use crate::refs::{PocState, RefPic, slice_lists};
use crate::scan::tiles_fit;
use crate::sei::{
    AlphaChannelInfo, PicTiming, parse_alpha_channel_info, parse_pic_timing, parse_picture_hash,
    parse_stereo_views,
};
use crate::slice::{LongTermRef, SliceHeader, SliceType};
use crate::syntax::{Picture, decode_slice_segment};
use crate::wavefront;
use crate::{Cancel, Error};

/// A decoded picture of one layer/view returned by [`SequenceDecoder::decode_layers`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LayerFrame {
    /// `nuh_layer_id` of the decoded picture (`0` for the base view).
    pub layer_id: u8,
    /// `ViewId` from the VPS extension (falls back to `layer_id` when absent).
    pub view_id: u16,
    /// `PicOrderCntVal` of the picture.
    pub poc: i32,
    /// Decoded picture, cropped to its conformance window.
    pub frame: Frame,
}

/// A decoded picture kept for reference.
#[derive(Debug, Clone)]
struct DecodedPicture {
    poc: i32,
    /// The filtered picture at its coded size (before cropping).
    frame: Frame,
    /// Its motion, for temporal motion vector prediction.
    motion: MotionField,
    /// Cb and Cr when the colour planes are coded apart: `frame` is then the luma alone.
    other_planes: Vec<(Frame, MotionField)>,
    /// Marked as used for long-term reference.
    long_term: bool,
}

impl DecodedPicture {
    /// What pictures predict from: the picture, or its `colour_plane_id` coded apart.
    fn reference(&self, colour_plane_id: u8) -> Option<(&Frame, &MotionField)> {
        match colour_plane_id {
            0 => Some((&self.frame, &self.motion)),
            c => self
                .other_planes
                .get(usize::from(c) - 1)
                .map(|p| (&p.0, &p.1)),
        }
    }

    /// The picture with all its colours.
    fn whole(&self) -> Cow<'_, Frame> {
        let [(cb, _), (cr, _)] = &self.other_planes[..] else {
            return Cow::Borrowed(&self.frame);
        };
        let mut whole = self.frame.clone();
        whole.chroma_format = 3;
        for (c, plane) in [(1, cb), (2, cr)] {
            whole.widths[c] = plane.widths[0];
            whole.heights[c] = plane.heights[0];
            whole.planes[c].clone_from(&plane.planes[0]);
        }
        Cow::Owned(whole)
    }
}

/// Per-layer DPB and POC state for non-base layers (`nuh_layer_id > 0`).
#[derive(Debug, Default)]
struct LayerState {
    poc: PocState,
    dpb: Vec<DecodedPicture>,
    started: bool,
    skip_rasl: bool,
}

/// Decodes the pictures of an HEVC sequence one at a time, in decoding order.
#[derive(Debug, Default)]
pub struct SequenceDecoder {
    options: DecodeOptions,
    sets: ParameterSets,
    poc: PocState,
    dpb: Vec<DecodedPicture>,
    /// A coded video sequence has started (an IRAP picture was decoded).
    started: bool,
    /// The last IRAP picture started a new sequence, so its RASL pictures cannot be decoded.
    skip_rasl: bool,
    /// Extra per-layer state for multi-view (MV-HEVC) streams; empty for single-layer.
    extra_layers: Vec<(u8, LayerState)>,
    /// Active base-layer SPS ID, for metadata getters.
    active_base_sps: Option<u8>,
    /// `pic_timing` SEI parsed from the most recently decoded base-layer picture.
    last_pic_timing: Option<PicTiming>,
    /// The last alpha channel information.
    alpha_info: Option<AlphaChannelInfo>,
    /// `ViewId` of the left and right views, as last told.
    stereo_views: Option<(u16, u16)>,
    /// Result of the decoded picture hash check for the most recently decoded base-layer picture.
    last_hash_check: Option<&'static str>,
    /// Decoded pictures waiting to be output in display order: POC, `PicLatencyCount` and
    /// cropped picture.
    pending: Vec<(i32, u32, Frame)>,
    /// Decoded multi-layer access units waiting to be output in display order.
    pending_layers: Vec<(i32, u32, Vec<LayerFrame>)>,
    /// Facts about the last decoded picture, for output in display order.
    last: LastPicture,
    pub(crate) cancel: Cancel,
}

/// The last decoded picture: its POC, whether it started a new coded video sequence, whether
/// it is output (`pic_output_flag`), and `sps_max_num_reorder_pics`.
#[derive(Debug, Default, Clone, Copy)]
struct LastPicture {
    poc: i32,
    new_sequence: bool,
    /// `NoOutputOfPriorPicsFlag`: the waiting pictures are dropped, not output.
    drop_prior: bool,
    output: bool,
    max_num_reorder: usize,
    max_dec_pic_buffering: usize,
    /// `SpsMaxLatencyPictures`, if limited.
    max_latency: Option<u32>,
}

impl SequenceDecoder {
    /// A decoder with no parameter sets and no reference pictures.
    pub fn new(options: DecodeOptions) -> Self {
        Self {
            options,
            ..Self::default()
        }
    }

    /// Decoding fails with [`Error::Cancelled`] soon after `flag` becomes `true`: it is read at
    /// each row of coding tree blocks.
    pub fn set_cancel(&mut self, flag: Arc<AtomicBool>) {
        self.cancel = Cancel(Some(flag));
    }

    /// Adds the parameter sets (VPS, SPS, PPS) of an Annex B stream, such as the NAL units of
    /// an `hvcC` box. Of the other NAL units, only the messages about
    /// [transparency](Self::alpha_channel_info) and [stereo views](Self::stereo_view_ids) are read.
    pub fn add_parameter_sets(&mut self, stream: &[u8]) -> Result<(), Error> {
        for nal in split_annex_b(stream).filter(|nal| is_read(nal)) {
            if let Ok(nal) = NalUnit::parse(nal) {
                self.read_layer_messages(&nal);
            }
        }
        self.sets
            .add_raw_units(split_annex_b(stream), false, self.cancel.flag())
    }

    /// Like [`decode`](Self::decode), from the NAL units (without start codes) of a picture whose
    /// parameter sets are all in `base` or before its first slice: earlier ones are forgotten.
    #[doc(hidden)]
    pub fn decode_units<'n>(
        &mut self,
        base: Option<&ParameterSets>,
        units: impl IntoIterator<Item = &'n [u8]>,
    ) -> Result<Frame, Error> {
        let (units, nals) = self.parse_units(units)?;
        let first = first_base_slice(&nals)?;
        let leading = nals
            .iter()
            .take_while(|n| !n.header.unit_type.is_slice())
            .filter(|n| n.header.layer_id == 0);
        self.sets = ParameterSets::of_picture(base, leading, first, self.cancel.flag())?;
        self.decode_nals_or_skip(&units, &nals)?
            .ok_or(Error::Unimplemented(
                "RASL picture after a random access point (its references are missing)",
            ))
    }

    /// Forgets the reference pictures: the next picture must be a random access point.
    pub fn reset(&mut self) {
        self.dpb.clear();
        self.poc = PocState::default();
        self.started = false;
        self.skip_rasl = false;
        self.extra_layers.clear();
        self.pending.clear();
        self.pending_layers.clear();
        self.last_pic_timing = None;
        self.last_hash_check = None;
    }

    /// Result of the decoded picture hash check for the most recently decoded picture.
    pub fn last_hash_check(&self) -> HashCheck {
        match self.last_hash_check {
            Some(kind) => HashCheck::Verified(kind),
            None => HashCheck::NotChecked,
        }
    }

    fn base_sps(&self) -> Option<&Sps> {
        if let Some(id) = self.active_base_sps
            && let Some(sps) = self.sets.sps[usize::from(id)].as_ref()
        {
            return Some(sps);
        }
        self.sets.sps.iter().find_map(Option::as_ref)
    }

    /// Timing information from the active SPS VUI, falling back to its VPS.
    pub fn timing_info(&self) -> Option<TimingInfo> {
        let sps = self.base_sps()?;
        sps.vui
            .as_ref()
            .and_then(|v| v.timing_info)
            .or_else(|| self.sets.vps_of(sps).and_then(|v| v.timing_info))
    }

    /// HRD parameters from the active SPS VUI, falling back to its VPS.
    pub fn hrd_parameters(&self) -> Option<&HrdParameters> {
        let sps = self.base_sps()?;
        sps.vui
            .as_ref()
            .and_then(|v| v.hrd.as_ref())
            .or_else(|| self.sets.vps_of(sps).and_then(|v| v.hrd.as_ref()))
    }

    /// `field_seq_flag` from the active SPS VUI (false when absent).
    pub fn field_seq(&self) -> bool {
        self.base_sps()
            .and_then(|s| s.vui.as_ref())
            .is_some_and(|v| v.field_seq_flag)
    }

    /// `frame_field_info_present_flag` from the active SPS VUI (false when absent).
    pub fn frame_field_info_present(&self) -> bool {
        self.base_sps()
            .and_then(|s| s.vui.as_ref())
            .is_some_and(|v| v.frame_field_info_present_flag)
    }

    /// `pic_timing` SEI parsed from the most recently decoded base-layer picture, if present.
    pub fn last_pic_timing(&self) -> Option<PicTiming> {
        self.last_pic_timing
    }

    /// Available `(layer_id, view_id)` pairs signalled in the active VPS extension.
    pub fn view_ids(&self) -> Vec<(u8, u16)> {
        let Some(ext) = self.vps_extension() else {
            return Vec::new();
        };
        ext.layer_ids
            .iter()
            .map(|&lid| (lid, ext.view_id_of(lid)))
            .collect()
    }

    /// The layer of [`decode_layers`](Self::decode_layers) that holds the alpha plane of the base
    /// one, as its luma: videos with transparency made by Apple devices have one.
    pub fn alpha_layer(&self) -> Option<u8> {
        self.vps_extension()?.alpha_layer()
    }

    /// The layers of [`decode_layers`](Self::decode_layers) that show the scene from another side,
    /// the base layer first: two for a stereo video. Alpha planes and depth maps are left out.
    pub fn view_layers(&self) -> Vec<u8> {
        self.vps_extension()
            .map_or_else(|| vec![0], |ext| ext.view_layers())
    }

    /// How to read the samples of [`alpha_layer`](Self::alpha_layer), if the stream tells.
    pub fn alpha_channel_info(&self) -> Option<AlphaChannelInfo> {
        self.alpha_info
    }

    /// `ViewId` of the views for the left eye and for the right one, if the stream tells:
    /// [`view_ids`](Self::view_ids) gives those of the layers.
    pub fn stereo_view_ids(&self) -> Option<(u16, u16)> {
        self.stereo_views
    }

    fn vps_extension(&self) -> Option<&VpsExtension> {
        self.sets.vps_of(self.base_sps()?)?.extension.as_ref()
    }

    /// Reads what tells how to show the layers together. The pictures decode without it: a damaged
    /// message is left out.
    fn read_layer_messages(&mut self, nal: &NalUnit<'_>) {
        if nal.header.unit_type != NalUnitType::PrefixSei {
            return;
        }
        if let Ok(Some(info)) = parse_alpha_channel_info(&nal.rbsp) {
            self.alpha_info = Some(info);
        }
        if let Ok(Some(views)) = parse_stereo_views(&nal.rbsp) {
            self.stereo_views = Some(views);
        }
    }

    /// Decodes the next picture. `stream` is an Annex B stream holding the NAL units of one
    /// picture (an access unit), parameter sets included if any; the picture is returned
    /// cropped to its conformance window.
    ///
    /// For multi-view (MV-HEVC) access units, decodes only the base layer (`layer_id == 0`);
    /// use [`decode_layers`](Self::decode_layers) to decode all views.
    pub fn decode(&mut self, stream: &[u8]) -> Result<Frame, Error> {
        self.decode_or_skip(stream)?.ok_or(Error::Unimplemented(
            "RASL picture after a random access point (its references are missing)",
        ))
    }

    /// Like [`decode`](Self::decode), but returns `Ok(None)` when a leading RASL picture after
    /// an open-GOP random access point (`CRA` / `BLA`) is skipped because its references are
    /// unavailable.
    pub fn decode_or_skip(&mut self, stream: &[u8]) -> Result<Option<Frame>, Error> {
        let (units, nals) = self.parse_units(split_annex_b(stream))?;
        self.sets.add_nals_batch(
            nals.iter().take_while(|n| !n.header.unit_type.is_slice()),
            self.cancel.flag(),
        )?;
        self.decode_nals_or_skip(&units, &nals)
    }

    /// The NAL units that are read, as sent and unescaped.
    #[allow(clippy::type_complexity)] // a pair of lists that `decode_slices` takes apart
    fn parse_units<'n>(
        &self,
        raw_units: impl IntoIterator<Item = &'n [u8]>,
    ) -> Result<(Vec<&'n [u8]>, Vec<NalUnit<'n>>), Error> {
        let mut units: Vec<&'n [u8]> = Vec::new();
        let mut nals: Vec<NalUnit<'n>> = Vec::new();
        for (idx, nal) in raw_units.into_iter().filter(|nal| is_read(nal)).enumerate() {
            if idx & 255 == 0 {
                self.cancel.check()?;
            }
            units.push(nal);
            nals.push(NalUnit::parse(nal)?);
        }
        Ok((units, nals))
    }

    fn decode_nals_or_skip(
        &mut self,
        units: &[&[u8]],
        nals: &[NalUnit<'_>],
    ) -> Result<Option<Frame>, Error> {
        self.last_hash_check = None;
        let first = first_base_slice(nals)?;
        let nal_type = match first.header.unit_type {
            NalUnitType::IrapSlice(t) | NalUnitType::OtherSlice(t) => t,
            _ => unreachable!("a slice NAL unit"),
        };
        let irap = matches!(first.header.unit_type, NalUnitType::IrapSlice(_));
        let header = SliceHeader::parse(&first.rbsp, &first.header, &self.sets, None)?;
        let intra_start =
            !self.started && !irap && slices_are_intra_layer(nals, &self.sets, &header, 0)?;
        let new_sequence = (irap && (nal_type != 21 || !self.started)) || intra_start;
        let output = header.pic_output_flag;
        if !self.started && !irap && !intra_start {
            return Err(Error::Invalid(
                "sequence does not start with a random access picture",
            ));
        }
        if irap || intra_start {
            self.skip_rasl = new_sequence;
            self.started = true;
        } else if (nal_type == 8 || nal_type == 9) && self.skip_rasl {
            return Ok(None);
        }

        let (pps, sps) = self
            .sets
            .get(usize::from(header.slice_pic_parameter_set_id))?;
        self.active_base_sps = Some(sps.sps_seq_parameter_set_id);
        let max_pixels = if self.options.max_pixels == 0 {
            DEFAULT_MAX_PIXELS
        } else {
            self.options.max_pixels
        };
        if u64::from(sps.pic_width_in_luma_samples) * u64::from(sps.pic_height_in_luma_samples)
            > max_pixels
        {
            return Err(Error::Unimplemented(
                "picture larger than the configured size limit",
            ));
        }
        if let Some(tiles) = &pps.tiles {
            let (width, height) = sps.pic_size_in_ctbs();
            if !tiles_fit(tiles, width, height) {
                return Err(Error::Invalid(
                    "tile layout does not match the picture size",
                ));
            }
        }
        let ff_present = sps
            .vui
            .as_ref()
            .is_some_and(|v| v.frame_field_info_present_flag);
        self.last_pic_timing = None;
        if ff_present {
            for nal in nals
                .iter()
                .take_while(|n| !n.header.unit_type.is_slice())
                .filter(|n| n.header.unit_type == NalUnitType::PrefixSei && n.header.layer_id == 0)
            {
                if let Some(pt) = parse_pic_timing(&nal.rbsp, true)? {
                    self.last_pic_timing = Some(pt);
                    break;
                }
            }
        }
        let poc = self.poc.next(
            header.slice_pic_order_cnt_lsb,
            sps.log2_max_pic_order_cnt_lsb,
            new_sequence,
            PocState::is_prev_tid0_candidate(nal_type, first.header.temporal_id),
        );

        update_dpb(
            &mut self.dpb,
            new_sequence,
            &header,
            poc,
            sps.log2_max_pic_order_cnt_lsb,
        )?;

        let picture = self.decode_slices(
            units,
            nals,
            sps.separate_colour_plane_flag,
            poc,
            0,
            &self.dpb,
            &[],
        )?;
        let frame = picture.whole();
        self.last_hash_check = verify_layer_hash(
            nals,
            0,
            sps.chroma_format_idc,
            &frame,
            self.options.verify_hash,
            self.options.skip_loop_filters,
        )?;
        let cropped = if sps.conf_win_offsets == [0; 4] {
            frame.into_owned()
        } else {
            frame.cropped(sps)
        };
        self.last = LastPicture {
            poc,
            new_sequence,
            drop_prior: irap
                && new_sequence
                && (nal_type == 21 || header.no_output_of_prior_pics_flag),
            output,
            max_num_reorder: sps.max_num_reorder_pics as usize,
            max_dec_pic_buffering: sps.max_dec_pic_buffering as usize,
            max_latency: (sps.max_latency_increase_plus1 != 0).then(|| {
                (sps.max_num_reorder_pics).saturating_add(sps.max_latency_increase_plus1 - 1)
            }),
        };
        self.dpb.push(picture);
        if nals
            .iter()
            .any(|n| n.header.unit_type == NalUnitType::Other(36))
        {
            self.started = false;
        }
        Ok(Some(cropped))
    }

    /// Decodes all layers/views of an access unit (MV-HEVC) in layer order.
    ///
    /// For single-layer access units, returns a single-element `Vec` with `layer_id == 0`.
    /// Returns [`Error::Unimplemented`] if an inter-layer reference has different dimensions,
    /// bit depth or chroma format than the current layer (SHVC spatial resampling).
    pub fn decode_layers(&mut self, stream: &[u8]) -> Result<Vec<LayerFrame>, Error> {
        self.last_hash_check = None;
        let (units, nals) = self.parse_units(split_annex_b(stream))?;
        let mut layer_order: Vec<u8> = Vec::new();
        for nal in &nals {
            self.read_layer_messages(nal);
            if nal.header.unit_type.is_slice() && !layer_order.contains(&nal.header.layer_id) {
                layer_order.push(nal.header.layer_id);
            }
        }
        self.sets.add_nals_batch(
            nals.iter().filter(|n| !n.header.unit_type.is_slice()),
            self.cancel.flag(),
        )?;
        if layer_order.is_empty() {
            return Err(Error::Invalid("no slice in access unit"));
        }

        let mut au_decoded: Vec<(u8, DecodedPicture)> = Vec::with_capacity(layer_order.len());
        let mut out: Vec<LayerFrame> = Vec::with_capacity(layer_order.len());
        let mut last_from: Option<LastPicture> = None;

        for layer_id in layer_order {
            let first = nals
                .iter()
                .find(|n| n.header.unit_type.is_slice() && n.header.layer_id == layer_id)
                .expect("layer has at least one slice");
            let nal_type = match first.header.unit_type {
                NalUnitType::IrapSlice(t) | NalUnitType::OtherSlice(t) => t,
                _ => unreachable!("a slice NAL unit"),
            };
            let irap = matches!(first.header.unit_type, NalUnitType::IrapSlice(_));
            let header = SliceHeader::parse(&first.rbsp, &first.header, &self.sets, None)?;
            let started = self.layer_started(layer_id);
            let intra_start =
                !started && !irap && slices_are_intra_layer(&nals, &self.sets, &header, layer_id)?;
            let new_sequence = (irap && (nal_type != 21 || !started)) || intra_start;
            let output = header.pic_output_flag;
            if !started && !irap && !intra_start {
                return Err(Error::Invalid(
                    "sequence does not start with a random access picture",
                ));
            }
            if irap || intra_start {
                self.set_layer_started(layer_id, true, new_sequence);
            } else if (nal_type == 8 || nal_type == 9) && self.layer_skip_rasl(layer_id) {
                continue;
            }

            let (pps, sps) = self
                .sets
                .get(usize::from(header.slice_pic_parameter_set_id))?;
            let max_pixels = if self.options.max_pixels == 0 {
                DEFAULT_MAX_PIXELS
            } else {
                self.options.max_pixels
            };
            if u64::from(sps.pic_width_in_luma_samples) * u64::from(sps.pic_height_in_luma_samples)
                > max_pixels
            {
                return Err(Error::Unimplemented(
                    "picture larger than the configured size limit",
                ));
            }
            if pps.changes_reference_layers && !header.active_ref_layer_ids.is_empty() {
                return Err(Error::Unimplemented(
                    "inter-layer resampling or colour mapping (SHVC)",
                ));
            }
            if let Some(tiles) = &pps.tiles {
                let (width, height) = sps.pic_size_in_ctbs();
                if !tiles_fit(tiles, width, height) {
                    return Err(Error::Invalid(
                        "tile layout does not match the picture size",
                    ));
                }
            }
            let sps_id = sps.sps_seq_parameter_set_id;
            let ff_present = sps
                .vui
                .as_ref()
                .is_some_and(|v| v.frame_field_info_present_flag);
            let log2_max_poc_lsb = sps.log2_max_pic_order_cnt_lsb;
            let conf_win = sps.conf_win_offsets;
            let planes_apart = sps.separate_colour_plane_flag;
            let chroma_fmt = sps.chroma_format_idc;
            let bit_depth = [sps.bit_depth_luma, sps.bit_depth_chroma];
            let coded_size = (
                sps.pic_width_in_luma_samples,
                sps.pic_height_in_luma_samples,
            );
            let view_id = self
                .sets
                .vps_of(sps)
                .and_then(|v| v.extension.as_ref())
                .map_or(u16::from(layer_id), |e| e.view_id_of(layer_id));
            let extension = self
                .sets
                .vps_of(sps)
                .and_then(|v| v.extension.as_ref())
                .cloned();
            if layer_id > 0 && extension.is_none() {
                return Err(Error::Invalid("layer without a valid VPS extension"));
            }
            if layer_id == 0 {
                self.active_base_sps = Some(sps_id);
                self.last_pic_timing = None;
                if ff_present {
                    for nal in nals.iter().filter(|n| {
                        n.header.unit_type == NalUnitType::PrefixSei && n.header.layer_id == 0
                    }) {
                        if let Some(pt) = parse_pic_timing(&nal.rbsp, true)? {
                            self.last_pic_timing = Some(pt);
                            break;
                        }
                    }
                }
            }

            let poc = self.layer_poc_next(
                layer_id,
                header.slice_pic_order_cnt_lsb,
                log2_max_poc_lsb,
                new_sequence,
                PocState::is_prev_tid0_candidate(nal_type, first.header.temporal_id),
            );

            // Validate and collect inter-layer reference pictures decoded earlier in this AU.
            let mut il_refs: Vec<(u8, bool, &DecodedPicture)> = Vec::new();
            for &ref_lid in &header.active_ref_layer_ids {
                let Some((_, ref_pic)) = au_decoded.iter().find(|(lid, _)| *lid == ref_lid) else {
                    return Err(Error::Invalid(
                        "inter-layer reference picture is not present in access unit",
                    ));
                };
                if ref_pic.frame.widths[0] != coded_size.0
                    || ref_pic.frame.heights[0] != coded_size.1
                    || ref_pic.frame.bit_depth != bit_depth
                    || ref_pic.frame.chroma_format != chroma_fmt
                {
                    return Err(Error::Unimplemented(
                        "inter-layer spatial resampling (SHVC)",
                    ));
                }
                let in_il0 = extension
                    .as_ref()
                    .is_none_or(|e| e.in_inter_layer0(layer_id, ref_lid));
                il_refs.push((ref_lid, in_il0, ref_pic));
            }
            let il_slice: Vec<(bool, &DecodedPicture)> = il_refs
                .into_iter()
                .map(|(_, in_il0, pic)| (in_il0, pic))
                .collect();

            let stored = {
                if layer_id == 0 {
                    update_dpb(&mut self.dpb, new_sequence, &header, poc, log2_max_poc_lsb)?;
                    self.decode_slices(&units, &nals, planes_apart, poc, 0, &self.dpb, &il_slice)?
                } else {
                    let pos = self.ensure_extra_layer(layer_id);
                    update_dpb(
                        &mut self.extra_layers[pos].1.dpb,
                        new_sequence,
                        &header,
                        poc,
                        log2_max_poc_lsb,
                    )?;
                    self.decode_slices(
                        &units,
                        &nals,
                        planes_apart,
                        poc,
                        layer_id,
                        &self.extra_layers[pos].1.dpb,
                        &il_slice,
                    )?
                }
            };
            let frame = stored.whole();
            let verified = verify_layer_hash(
                &nals,
                layer_id,
                chroma_fmt,
                &frame,
                self.options.verify_hash,
                self.options.skip_loop_filters,
            )?;
            if layer_id == 0 {
                self.last_hash_check = verified;
            }

            let (_, sps) = self
                .sets
                .get(usize::from(header.slice_pic_parameter_set_id))?;
            let cropped = if conf_win == [0; 4] {
                frame.into_owned()
            } else {
                frame.cropped(sps)
            };
            if layer_id == 0 || last_from.is_none() {
                last_from = Some(LastPicture {
                    poc,
                    new_sequence,
                    drop_prior: irap
                        && new_sequence
                        && (nal_type == 21 || header.no_output_of_prior_pics_flag),
                    output,
                    max_num_reorder: sps.max_num_reorder_pics as usize,
                    max_dec_pic_buffering: sps.max_dec_pic_buffering as usize,
                    max_latency: (sps.max_latency_increase_plus1 != 0).then(|| {
                        sps.max_num_reorder_pics
                            .saturating_add(sps.max_latency_increase_plus1 - 1)
                    }),
                });
            }
            au_decoded.push((layer_id, stored.clone()));
            if layer_id == 0 {
                self.dpb.push(stored);
            } else {
                let pos = self.ensure_extra_layer(layer_id);
                self.extra_layers[pos].1.dpb.push(stored);
            }
            out.push(LayerFrame {
                layer_id,
                view_id,
                poc,
                frame: cropped,
            });
        }

        if let Some(last) = last_from {
            self.last = last;
        }
        if nals
            .iter()
            .any(|n| n.header.unit_type == NalUnitType::Other(36))
        {
            self.started = false;
            for (_, state) in &mut self.extra_layers {
                state.started = false;
            }
        }
        Ok(out)
    }

    /// Like [`decode_layers`](Self::decode_layers), but outputs decoded multi-layer access units
    /// in display order. Call [`flush_layers`](Self::flush_layers) after the last access unit.
    pub fn decode_layers_in_display_order(
        &mut self,
        stream: &[u8],
    ) -> Result<Vec<Vec<LayerFrame>>, Error> {
        let layers = self.decode_layers(stream)?;
        let last = self.last;
        let mut out = Vec::new();
        if last.drop_prior {
            self.pending_layers.clear();
        } else if last.new_sequence {
            out = self.flush_layers();
        } else {
            loop {
                let refs_len = self.dpb.len().saturating_sub(1);
                let refs = &self.dpb[..refs_len];
                let waiting_only = self
                    .pending_layers
                    .iter()
                    .filter(|p| !refs.iter().any(|r| r.poc == p.0))
                    .count();
                let fullness = refs.len() + waiting_only;
                let mut waiting = self.pending_layers.iter();
                if waiting.all(|p| last.output && p.0 > last.poc)
                    || !(self.pending_layers.len() > last.max_num_reorder
                        || self.layers_latency_exceeded(last.max_latency)
                        || fullness >= last.max_dec_pic_buffering)
                {
                    break;
                }
                out.push(self.pop_first_layers());
            }
        }
        if last.output && !layers.is_empty() {
            for p in &mut self.pending_layers {
                p.1 += 1;
            }
            self.pending_layers.push((last.poc, 0, layers));
        }
        while !self.pending_layers.is_empty()
            && (self.pending_layers.len() > last.max_num_reorder
                || self.layers_latency_exceeded(last.max_latency))
        {
            out.push(self.pop_first_layers());
        }
        Ok(out)
    }

    /// Outputs all multi-layer access units still waiting in display order.
    pub fn flush_layers(&mut self) -> Vec<Vec<LayerFrame>> {
        let mut out = Vec::with_capacity(self.pending_layers.len());
        while !self.pending_layers.is_empty() {
            out.push(self.pop_first_layers());
        }
        out
    }

    fn ensure_extra_layer(&mut self, layer_id: u8) -> usize {
        if let Some(pos) = self
            .extra_layers
            .iter()
            .position(|(lid, _)| *lid == layer_id)
        {
            pos
        } else {
            self.extra_layers.push((layer_id, LayerState::default()));
            self.extra_layers.len() - 1
        }
    }

    fn layer_started(&self, layer_id: u8) -> bool {
        if layer_id == 0 {
            self.started
        } else {
            self.extra_layers
                .iter()
                .find(|(lid, _)| *lid == layer_id)
                .is_some_and(|(_, s)| s.started)
        }
    }

    fn layer_skip_rasl(&self, layer_id: u8) -> bool {
        if layer_id == 0 {
            self.skip_rasl
        } else {
            self.extra_layers
                .iter()
                .find(|(lid, _)| *lid == layer_id)
                .is_some_and(|(_, s)| s.skip_rasl)
        }
    }

    fn set_layer_started(&mut self, layer_id: u8, started: bool, skip_rasl: bool) {
        if layer_id == 0 {
            self.started = started;
            self.skip_rasl = skip_rasl;
        } else {
            let pos = self.ensure_extra_layer(layer_id);
            self.extra_layers[pos].1.started = started;
            self.extra_layers[pos].1.skip_rasl = skip_rasl;
        }
    }

    fn layer_poc_next(
        &mut self,
        layer_id: u8,
        poc_lsb: u32,
        log2_max_poc_lsb: u8,
        new_sequence: bool,
        prev_tid0_candidate: bool,
    ) -> i32 {
        if layer_id == 0 {
            self.poc
                .next(poc_lsb, log2_max_poc_lsb, new_sequence, prev_tid0_candidate)
        } else {
            let pos = self.ensure_extra_layer(layer_id);
            self.extra_layers[pos].1.poc.next(
                poc_lsb,
                log2_max_poc_lsb,
                new_sequence,
                prev_tid0_candidate,
            )
        }
    }

    /// Like [`decode`](Self::decode), but returns pictures in display order, with the output
    /// process of §C.5.2 ("bumping"): a picture is output once too many pictures wait, a
    /// latency limit is reached, or the DPB is full. The result holds zero or more pictures;
    /// call [`flush`](Self::flush) after the last access unit. Pictures with
    /// `pic_output_flag` = 0 are not returned.
    pub fn decode_in_display_order(&mut self, stream: &[u8]) -> Result<Vec<Frame>, Error> {
        let frame = self.decode(stream)?;
        let last = self.last;
        let mut out = Vec::new();
        if last.drop_prior {
            // NoOutputOfPriorPicsFlag: the waiting pictures are dropped.
            self.pending.clear();
        } else if last.new_sequence {
            // A new coded video sequence: every waiting picture comes first.
            out = self.flush();
        } else {
            // Before the current picture is stored (§C.5.2.2). The DPB holds the reference
            // pictures (the current one included, last) and the pictures waiting for output. Those
            // that follow the current one stay, even if the DPB is too small for the stream, as
            // some of x265 declare: they would be output before it.
            loop {
                let refs = &self.dpb[..self.dpb.len() - 1];
                let waiting_only = self
                    .pending
                    .iter()
                    .filter(|p| !refs.iter().any(|r| r.poc == p.0))
                    .count();
                let fullness = refs.len() + waiting_only;
                let mut waiting = self.pending.iter();
                if waiting.all(|p| last.output && p.0 > last.poc)
                    || !(self.pending.len() > last.max_num_reorder
                        || self.latency_exceeded(last.max_latency)
                        || fullness >= last.max_dec_pic_buffering)
                {
                    break;
                }
                out.push(self.pop_first());
            }
        }
        // The current picture (§C.5.2.3).
        if last.output {
            for p in &mut self.pending {
                p.1 += 1;
            }
            self.pending.push((last.poc, 0, frame));
        }
        while !self.pending.is_empty()
            && (self.pending.len() > last.max_num_reorder
                || self.latency_exceeded(last.max_latency))
        {
            out.push(self.pop_first());
        }
        Ok(out)
    }

    /// Whether a waiting picture has reached `SpsMaxLatencyPictures`.
    fn latency_exceeded(&self, max_latency: Option<u32>) -> bool {
        max_latency.is_some_and(|max| self.pending.iter().any(|p| p.1 >= max))
    }

    fn layers_latency_exceeded(&self, max_latency: Option<u32>) -> bool {
        max_latency.is_some_and(|max| self.pending_layers.iter().any(|p| p.1 >= max))
    }

    /// The pictures still waiting for output, in display order (see
    /// [`decode_in_display_order`](Self::decode_in_display_order)).
    pub fn flush(&mut self) -> Vec<Frame> {
        let mut out = Vec::with_capacity(self.pending.len());
        while !self.pending.is_empty() {
            out.push(self.pop_first());
        }
        out
    }

    /// Removes the waiting picture with the smallest POC.
    fn pop_first(&mut self) -> Frame {
        let i = (0..self.pending.len())
            .min_by_key(|&i| self.pending[i].0)
            .expect("a waiting picture");
        self.pending.remove(i).2
    }

    fn pop_first_layers(&mut self) -> Vec<LayerFrame> {
        let i = (0..self.pending_layers.len())
            .min_by_key(|&i| self.pending_layers[i].0)
            .expect("a waiting access unit");
        self.pending_layers.remove(i).2
    }

    /// Decodes the slices of `layer_id` in the current picture, whose POC is `poc`.
    #[allow(clippy::too_many_arguments)] // what tells a picture of a layer from the others
    fn decode_slices(
        &self,
        units: &[&[u8]],
        nals: &[NalUnit<'_>],
        planes_apart: bool,
        poc: i32,
        layer_id: u8,
        dpb: &[DecodedPicture],
        il_refs: &[(bool, &DecodedPicture)],
    ) -> Result<DecodedPicture, Error> {
        let plane = |id| self.decode_plane(units, nals, poc, layer_id, id, dpb, il_refs);
        let (frame, motion) = plane(0)?;
        Ok(DecodedPicture {
            poc,
            frame,
            motion,
            // Each colour plane coded apart is a monochrome picture (§8.1.1).
            other_planes: if planes_apart {
                vec![plane(1)?, plane(2)?]
            } else {
                Vec::new()
            },
            long_term: false,
        })
    }

    /// Decodes the slices of [`decode_slices`](Self::decode_slices) of one `colour_plane_id`, 0 if
    /// the colour planes are not coded apart.
    #[allow(clippy::too_many_arguments)] // those of `decode_slices` and the plane
    fn decode_plane(
        &self,
        units: &[&[u8]],
        nals: &[NalUnit<'_>],
        poc: i32,
        layer_id: u8,
        colour_plane_id: u8,
        dpb: &[DecodedPicture],
        il_refs: &[(bool, &DecodedPicture)],
    ) -> Result<(Frame, MotionField), Error> {
        let pictures: Vec<RefPic> = dpb
            .iter()
            .enumerate()
            .map(|(slot, p)| RefPic {
                slot,
                poc: p.poc,
                long_term: p.long_term,
            })
            .collect();
        let all_pics: Vec<(&Frame, &MotionField)> = dpb
            .iter()
            .chain(il_refs.iter().map(|(_, p)| *p))
            .map(|p| p.reference(colour_plane_id))
            .collect::<Option<_>>()
            .ok_or(Error::Invalid(
                "reference picture without separate colour planes",
            ))?;
        let mut il0: Vec<RefPic> = Vec::new();
        let mut il1: Vec<RefPic> = Vec::new();
        for (i, &(in_il0, _)) in il_refs.iter().enumerate() {
            let rp = RefPic {
                slot: dpb.len() + i,
                poc,
                long_term: true,
            };
            if in_il0 {
                il0.push(rp);
            } else {
                il1.push(rp);
            }
        }

        let mut state: Option<(Picture<'_>, Reconstructor<'_>)> = None;
        let mut previous: Option<SliceHeader> = None;
        for (unit, nal) in units.iter().zip(nals) {
            if !nal.header.unit_type.is_slice() || nal.header.layer_id != layer_id {
                continue;
            }
            let first_in_pic = nal.rbsp.first().is_some_and(|b| b & 0x80 != 0);
            if first_in_pic && previous.is_some() {
                return Err(Error::Invalid("access unit holds more than one picture"));
            }
            let header = SliceHeader::parse(&nal.rbsp, &nal.header, &self.sets, previous.as_ref())?;
            if header.colour_plane_id != colour_plane_id {
                if !header.dependent_slice_segment_flag {
                    previous = Some(header);
                }
                continue;
            }
            let (pps, sps) = self
                .sets
                .get(usize::from(header.slice_pic_parameter_set_id))?;
            let (pic, recon) = state.get_or_insert_with(|| {
                let mut state = (
                    Picture::from_unset(sps, pps, Default::default()),
                    Reconstructor::from_unset(sps, pps, Default::default(), None),
                );
                state.0.cancel = self.cancel.clone();
                state.1.cancel = self.cancel.clone();
                state
            });
            if !std::ptr::eq(pic.sps, sps) || !std::ptr::eq(pic.pps, pps) {
                return Err(Error::Invalid(
                    "slices of one picture use different parameter sets",
                ));
            }
            recon.start_slice(&header);
            let filter = !self.options.skip_loop_filters;
            recon.set_decoding_threads(self.options.max_threads, filter);

            // Reference picture lists (§8.3.4 / §G.8.3.4) and collocated picture (§8.5.3.2.8).
            let inter = header.slice_type != SliceType::I;
            let with_current = pps.scc_extension.curr_pic_ref_enabled_flag;
            let mut lt_curr = Vec::new();
            if inter {
                for lt in header.long_term_refs.iter().filter(|l| l.used_by_curr_pic) {
                    let slot =
                        find_long_term(dpb, lt, poc, &header, sps.log2_max_pic_order_cnt_lsb)
                            .ok_or(Error::Invalid("long-term reference picture is missing"))?;
                    lt_curr.push(pictures[slot]);
                }
                // The current picture, in no slot, is a long-term one until it is decoded.
                lt_curr.extend(with_current.then_some(RefPic {
                    slot: all_pics.len(),
                    poc,
                    long_term: true,
                }));
            }
            let il = [&il0[..], &il1[..]];
            let lists = slice_lists(&header, poc, &pictures, &lt_curr, il, with_current)?;
            recon.set_references(
                [0, 1].map(|l| {
                    lists[l]
                        .iter()
                        .map(|r| {
                            // The deblocking filter tells reference pictures apart by POC, which
                            // all layers of an access unit share. Inter-layer ones are long-term,
                            // whose POC is not used for anything else.
                            let picture = all_pics.get(r.slot).map(|p| p.0);
                            let id = match r.slot.checked_sub(dpb.len()) {
                                Some(layer) if picture.is_some() => i32::MIN + layer as i32,
                                _ => r.poc,
                            };
                            (picture, id, r.long_term)
                        })
                        .collect()
                }),
                [header.pred_weights.clone(), header.pred_weights_l1.clone()],
            );
            let pocs = [0, 1].map(|l| lists[l].iter().map(|r| r.poc).collect::<Vec<i32>>());
            let long_term =
                [0, 1].map(|l| lists[l].iter().map(|r| r.long_term).collect::<Vec<bool>>());
            let mut col = None;
            if inter && header.slice_temporal_mvp_enabled_flag {
                let from = usize::from(!header.collocated_from_l0_flag);
                let r = lists[from]
                    .get(usize::from(header.collocated_ref_idx))
                    .ok_or(Error::Invalid("collocated_ref_idx out of range"))?;
                let (_, motion) = all_pics
                    .get(r.slot)
                    .ok_or(Error::Invalid("the collocated picture is the current one"))?;
                col = Some(*motion);
            }
            let refs = SliceRefs {
                poc,
                lists: [&pocs[0], &pocs[1]],
                long_term: [&long_term[0], &long_term[1]],
                col,
                collocated_from_l0: header.collocated_from_l0_flag,
                no_backward_pred: pocs.iter().flatten().all(|&p| p <= poc),
                pic_size: (
                    sps.pic_width_in_luma_samples,
                    sps.pic_height_in_luma_samples,
                ),
                log2_ctb: sps.log2_ctb_size,
            };
            let refs = inter.then_some(&refs);
            let qp = header.slice_qp_y(&self.sets)?;
            let rows = (recon.threads > 1)
                .then(|| wavefront::substreams(&header, sps, pps, &unit[2..]))
                .flatten();
            if rows.is_some_and(|rows| {
                wavefront::decode(recon, &header, qp, &rows, refs, filter).is_ok()
            }) {
                pic.decoded_ctbs = pic.layout.width * pic.layout.height;
            } else {
                let data = &nal.rbsp[header.header_size..];
                recon.set_grids();
                decode_slice_segment(pic, &header, qp, data, refs, recon)?;
                if let Some(e) = recon.error.take() {
                    return Err(e);
                }
            }
            if !header.dependent_slice_segment_flag {
                previous = Some(header);
            }
        }
        let (pic, recon) = state.ok_or(Error::Invalid("no slice in access unit"))?;
        if !pic.is_complete() {
            return Err(Error::Invalid("picture is incomplete"));
        }
        let finished = recon.finish_with_motion(self.options.skip_loop_filters, poc);
        self.cancel.check()?;
        Ok(finished)
    }
}

/// Applies reference picture set marking (§8.3.2) to one layer's DPB.
fn update_dpb(
    dpb: &mut Vec<DecodedPicture>,
    new_sequence: bool,
    header: &SliceHeader,
    poc: i32,
    log2_max_poc_lsb: u8,
) -> Result<(), Error> {
    if new_sequence {
        dpb.clear();
    } else {
        let mut long_term = Vec::new();
        for lt in &header.long_term_refs {
            match find_long_term(dpb, lt, poc, header, log2_max_poc_lsb) {
                Some(slot) => long_term.push(slot),
                None if lt.used_by_curr_pic => {
                    return Err(Error::Invalid(
                        "long-term reference picture is not in the decoded picture buffer",
                    ));
                }
                None => {}
            }
        }
        let short_term: Vec<i32> = header
            .st_rps
            .negative
            .iter()
            .chain(&header.st_rps.positive)
            .map(|r| poc.wrapping_add(r.delta_poc))
            .collect();
        let mut slot = 0;
        dpb.retain_mut(|p| {
            let lt = long_term.contains(&slot);
            slot += 1;
            p.long_term |= lt;
            lt || (!p.long_term && short_term.contains(&p.poc))
        });
    }
    if dpb.iter().any(|p| p.poc == poc) {
        return Err(Error::Invalid("two pictures with the same POC"));
    }
    if dpb.len() >= 16 {
        return Err(Error::Invalid(
            "more than 16 pictures in the decoded picture buffer",
        ));
    }
    Ok(())
}

/// Verifies the suffix SEI decoded picture hash for `layer_id`, if requested.
fn verify_layer_hash(
    nals: &[NalUnit<'_>],
    layer_id: u8,
    chroma_format_idc: u8,
    frame: &Frame,
    verify_hash: bool,
    skip_loop_filters: bool,
) -> Result<Option<&'static str>, Error> {
    if !verify_hash || skip_loop_filters {
        return Ok(None);
    }
    let components = if chroma_format_idc == 0 { 1 } else { 3 };
    for nal in nals
        .iter()
        .skip_while(|n| !n.header.unit_type.is_slice())
        .filter(|n| n.header.unit_type == NalUnitType::SuffixSei && n.header.layer_id == layer_id)
    {
        if let Some(expected) = parse_picture_hash(&nal.rbsp, components)? {
            if expected.compute_like(frame) != expected {
                return Err(Error::HashMismatch(expected.kind()));
            }
            return Ok(Some(expected.kind()));
        }
    }
    Ok(None)
}

/// The DPB slot of the long-term picture `lt` of the current picture (POC `poc`): the
/// picture with that POC, or with those POC LSBs when its MSBs are not coded (§8.3.2).
fn find_long_term(
    dpb: &[DecodedPicture],
    lt: &LongTermRef,
    poc: i32,
    header: &SliceHeader,
    log2_max_poc_lsb: u8,
) -> Option<usize> {
    let target = lt.poc(poc, header.slice_pic_order_cnt_lsb, log2_max_poc_lsb);
    let mask = (1i32 << log2_max_poc_lsb) - 1;
    dpb.iter().position(|p| {
        if lt.delta_poc_msb_cycle.is_some() {
            p.poc == target
        } else {
            p.poc & mask == target
        }
    })
}

fn first_base_slice<'a, 'n>(nals: &'a [NalUnit<'n>]) -> Result<&'a NalUnit<'n>, Error> {
    nals.iter()
        .find(|n| n.header.unit_type.is_slice() && n.header.layer_id == 0)
        .ok_or(Error::Invalid("no slice in access unit"))
}

/// Whether every slice of `layer_id` in the access unit is an I slice.
fn slices_are_intra_layer(
    nals: &[NalUnit<'_>],
    sets: &ParameterSets,
    first: &SliceHeader,
    layer_id: u8,
) -> Result<bool, Error> {
    if first.slice_type != SliceType::I {
        return Ok(false);
    }
    let mut previous = first.clone();
    for nal in nals
        .iter()
        .filter(|n| n.header.unit_type.is_slice() && n.header.layer_id == layer_id)
        .skip(1)
    {
        let header = SliceHeader::parse(&nal.rbsp, &nal.header, sets, Some(&previous))?;
        if header.slice_type != SliceType::I {
            return Ok(false);
        }
        if !header.dependent_slice_segment_flag {
            previous = header;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nal::access_units;

    /// Two pictures, one of I slices and one of P or B slices, with the decoder of the first.
    fn two_pictures() -> (SequenceDecoder, [NalUnit<'static>; 2]) {
        let units = access_units(include_bytes!("../tests/data/bframes.hevc"));
        let mut decoder = SequenceDecoder::new(DecodeOptions::new());
        decoder.decode(units[0]).unwrap();
        let slice = |unit| {
            let mut nals = split_annex_b(unit).map(|nal| NalUnit::parse(nal).unwrap());
            nals.find(|nal| nal.header.unit_type.is_slice()).unwrap()
        };
        (decoder, [slice(units[0]), slice(units[1])])
    }

    #[test]
    fn a_reference_picture_of_another_size_is_refused() {
        let units = access_units(include_bytes!("../tests/data/bframes.hevc"));
        for (width, height) in [(8, 0), (0, 8)] {
            let (mut decoder, _) = two_pictures();
            decoder.dpb[0].frame.widths[0] += width;
            decoder.dpb[0].frame.heights[0] += height;
            assert_eq!(
                decoder.decode(units[1]),
                Err(Error::Invalid("reference picture of another size"))
            );
        }
    }

    #[test]
    fn long_term_pictures_are_found_by_their_low_bits() {
        let (mut decoder, [_, slice]) = two_pictures();
        let mut header =
            SliceHeader::parse(&slice.rbsp, &slice.header, &decoder.sets, None).unwrap();
        decoder.dpb[0].poc = 300;
        let mut keeps = |poc_lsb, delta_poc_msb_cycle, used_by_curr_pic| {
            header.long_term_refs = vec![LongTermRef {
                poc_lsb,
                delta_poc_msb_cycle,
                used_by_curr_pic,
            }];
            let mut dpb = decoder.dpb.clone();
            update_dpb(&mut dpb, false, &header, 600, 8).map(|()| dpb.len())
        };
        assert_eq!(keeps(300 - 256, None, true), Ok(1));
        // A picture that is not there matters only if this one refers to it.
        assert_eq!(keeps(45, None, false), Ok(0));
        assert!(keeps(45, None, true).is_err());
    }

    #[test]
    fn a_picture_is_intra_when_all_its_slices_are() {
        let (decoder, [intra, inter]) = two_pictures();
        let mut other_layer = inter.clone();
        other_layer.header.layer_id = 1;
        let header = SliceHeader::parse(&intra.rbsp, &intra.header, &decoder.sets, None).unwrap();
        for (second, expected) in [(&intra, true), (&inter, false), (&other_layer, true)] {
            let nals = [intra.clone(), second.clone()];
            let found = slices_are_intra_layer(&nals, &decoder.sets, &header, 0);
            assert_eq!(found, Ok(expected));
        }
    }
}
