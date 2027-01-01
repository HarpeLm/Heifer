//! Slice segment header (H.265 §7.3.6.1).
//!
//! A picture is split into one or more slices; each starts with this header, followed by the
//! CABAC-coded slice data. HEIF still images only contain intra (I) slices; image sequences
//! also use P and B slices.

use crate::Error;
use crate::bitreader::BitReader;
use crate::nal::{NalHeader, NalUnitType};
use crate::params::{ParameterSets, ShortTermRps, Sps, parse_st_ref_pic_set};
use crate::refs::place_in_temp_list;

/// Explicit weighted prediction of one reference picture (§7.4.7.3): weight and offset of
/// luma, Cb and Cr, the offsets already scaled to the sample bit depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PredWeight {
    /// `LumaWeightL0`, `ChromaWeightL0[0]`, `ChromaWeightL0[1]`.
    pub weight: [i32; 3],
    /// Offsets of luma, Cb and Cr, shifted by `WpOffsetBdShift` (8-249, 8-250).
    pub offset: [i32; 3],
    /// `luma_log2_weight_denom`, `ChromaLog2WeightDenom`.
    pub log2_denom: [u8; 2],
}

/// `pred_weight_table()` (§7.3.6.3 / §F.7.3.6.3): the weights of `RefPicList0`, then those of
/// `RefPicList1` (`num_l1` is 0 for P slices).
fn parse_pred_weight_table(
    r: &mut BitReader<'_>,
    sps: &Sps,
    num_l0: usize,
    num_l1: usize,
    is_il_l0: &[bool],
    is_il_l1: &[bool],
) -> Result<(Vec<PredWeight>, Vec<PredWeight>), Error> {
    let luma_denom = r.ue_max(7, "luma_log2_weight_denom")? as u8;
    let chroma = sps.chroma_array_type() != 0;
    let chroma_denom = if chroma {
        let d = i32::from(luma_denom) + r.se_range(-7, 7, "delta_chroma_log2_weight_denom")?;
        if !(0..=7).contains(&d) {
            return Err(Error::Invalid("ChromaLog2WeightDenom out of range"));
        }
        d as u8
    } else {
        0
    };
    let high = sps.range_extension.high_precision_offsets_enabled_flag;
    let (bd_y, bd_c) = (
        i32::from(sps.bit_depth_luma),
        i32::from(sps.bit_depth_chroma),
    );
    let half_y = 1i32 << if high { bd_y - 1 } else { 7 };
    let half_c = 1i32 << if high { bd_c - 1 } else { 7 };
    let (shift_y, shift_c) = if high { (0, 0) } else { (bd_y - 8, bd_c - 8) };
    let mut list = |num: usize, is_il: &[bool]| -> Result<Vec<PredWeight>, Error> {
        // Inter-layer reference entries omit weight flags (§F.7.3.6.3).
        let mut luma_flags = vec![false; num];
        for (i, f) in luma_flags.iter_mut().enumerate() {
            if !is_il.get(i).copied().unwrap_or(false) {
                *f = r.flag()?;
            }
        }
        let mut chroma_flags = vec![false; num];
        if chroma {
            for (i, f) in chroma_flags.iter_mut().enumerate() {
                if !is_il.get(i).copied().unwrap_or(false) {
                    *f = r.flag()?;
                }
            }
        }
        let mut out = Vec::with_capacity(num);
        for i in 0..num {
            let mut weight = [1i32 << luma_denom, 1 << chroma_denom, 1 << chroma_denom];
            let mut offset = [0i32; 3];
            if luma_flags[i] {
                weight[0] += r.se_range(-128, 127, "delta_luma_weight")?;
                offset[0] = r.se_range(-half_y, half_y - 1, "luma_offset")? << shift_y;
            }
            if chroma_flags[i] {
                for j in 1..3 {
                    weight[j] += r.se_range(-128, 127, "delta_chroma_weight")?;
                    let delta = r.se_range(-4 * half_c, 4 * half_c - 1, "delta_chroma_offset")?;
                    let o = (half_c + delta - ((half_c * weight[j]) >> chroma_denom))
                        .clamp(-half_c, half_c - 1);
                    offset[j] = o << shift_c;
                }
            }
            out.push(PredWeight {
                weight,
                offset,
                log2_denom: [luma_denom, chroma_denom],
            });
        }
        Ok(out)
    };
    let l0 = list(num_l0, is_il_l0)?;
    let l1 = list(num_l1, is_il_l1)?;
    Ok((l0, l1))
}

fn ceil_log2(n: usize) -> u32 {
    if n <= 1 {
        0
    } else {
        usize::BITS - (n - 1).leading_zeros()
    }
}

/// The entries of a list, in the order of §G.8.3.4, that `pred_weight_table()` has nothing for:
/// inter-layer reference pictures, and the current one (`with_current`).
#[allow(clippy::too_many_arguments)]
fn entries_without_weight(
    list: usize,
    st_rps: &ShortTermRps,
    lt_used: usize,
    il0_len: usize,
    il1_len: usize,
    num_active: usize,
    list_entry: Option<&[u8]>,
    with_current: bool,
) -> Vec<bool> {
    if il0_len == 0 && il1_len == 0 && !with_current {
        return Vec::new();
    }
    let st_before = st_rps
        .negative
        .iter()
        .filter(|p| p.used_by_curr_pic)
        .count();
    let st_after = st_rps
        .positive
        .iter()
        .filter(|p| p.used_by_curr_pic)
        .count();
    let (first_st, first_il, second_st, second_il) = if list == 1 {
        (st_after, il1_len, st_before, il0_len)
    } else {
        (st_before, il0_len, st_after, il1_len)
    };
    let mut temp = Vec::with_capacity(first_st + first_il + second_st + lt_used + second_il);
    temp.extend(std::iter::repeat_n(false, first_st));
    temp.extend(std::iter::repeat_n(true, first_il));
    temp.extend(std::iter::repeat_n(false, second_st + lt_used));
    temp.extend(std::iter::repeat_n(true, second_il));
    temp.extend(with_current.then_some(true));
    if temp.is_empty() {
        return Vec::new();
    }
    let current_last = with_current && list == 0;
    (0..num_active)
        .map(|i| {
            place_in_temp_list(i, temp.len(), num_active, list_entry, current_last)
                .is_some_and(|place| temp[place])
        })
        .collect()
}

/// `slice_type` (Table 7-7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceType {
    /// Bi-predictive (0).
    B,
    /// Predictive (1).
    P,
    /// Intra (2).
    I,
}

/// A parsed slice segment header.
///
/// For dependent slice segments, the fields after `slice_segment_address` are copied from the
/// preceding independent slice segment, as required by the spec.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SliceHeader {
    /// `first_slice_segment_in_pic_flag`.
    pub first_slice_segment_in_pic_flag: bool,
    /// `no_output_of_prior_pics_flag` (IRAP pictures only).
    pub no_output_of_prior_pics_flag: bool,
    /// `slice_pic_parameter_set_id`.
    pub slice_pic_parameter_set_id: u8,
    /// `dependent_slice_segment_flag`.
    pub dependent_slice_segment_flag: bool,
    /// `slice_segment_address`: address of the first CTB, in raster scan order.
    pub slice_segment_address: u32,
    /// `slice_type`.
    pub slice_type: SliceType,
    /// `pic_output_flag` (true when absent).
    pub pic_output_flag: bool,
    /// `colour_plane_id` (only with separate colour planes).
    pub colour_plane_id: u8,
    /// `slice_pic_order_cnt_lsb` (0 for IDR pictures).
    pub slice_pic_order_cnt_lsb: u32,
    /// Short-term reference picture set of this slice.
    pub st_rps: ShortTermRps,
    /// Long-term reference pictures of this slice.
    pub long_term_refs: Vec<LongTermRef>,
    /// `short_term_ref_pic_set_sps_flag`: whether `st_rps` comes from the SPS (rather than
    /// being coded in this header).
    pub st_rps_from_sps: bool,
    /// `slice_temporal_mvp_enabled_flag`.
    pub slice_temporal_mvp_enabled_flag: bool,
    /// `num_ref_idx_l0_active_minus1`.
    pub num_ref_idx_l0_active_minus1: u8,
    /// `num_ref_idx_l1_active_minus1` (B slices; 0 for P and I slices).
    pub num_ref_idx_l1_active_minus1: u8,
    /// `cabac_init_flag`.
    pub cabac_init_flag: bool,
    /// `collocated_from_l0_flag` (inferred as true for P slices).
    pub collocated_from_l0_flag: bool,
    /// `collocated_ref_idx`.
    pub collocated_ref_idx: u8,
    /// `five_minus_max_num_merge_cand`.
    pub five_minus_max_num_merge_cand: u8,
    /// `use_integer_mv_flag`: motion vectors point at whole samples.
    pub use_integer_mv_flag: bool,
    /// `list_entry_l0` when `ref_pic_list_modification_flag_l0` is set.
    pub list_entry_l0: Option<Vec<u8>>,
    /// `list_entry_l1` when `ref_pic_list_modification_flag_l1` is set (B slices).
    pub list_entry_l1: Option<Vec<u8>>,
    /// `mvd_l1_zero_flag` (B slices).
    pub mvd_l1_zero_flag: bool,
    /// Explicit weighted prediction (`pred_weight_table()`), per entry of `RefPicList0`.
    pub pred_weights: Option<Vec<PredWeight>>,
    /// Explicit weighted prediction per entry of `RefPicList1` (B slices).
    pub pred_weights_l1: Option<Vec<PredWeight>>,
    /// `slice_sao_luma_flag`.
    pub slice_sao_luma_flag: bool,
    /// `slice_sao_chroma_flag`.
    pub slice_sao_chroma_flag: bool,
    /// `slice_qp_delta`.
    pub slice_qp_delta: i8,
    /// `slice_cb_qp_offset`.
    pub slice_cb_qp_offset: i8,
    /// `slice_cr_qp_offset`.
    pub slice_cr_qp_offset: i8,
    /// `PpsActQpOffsetY + slice_act_y_qp_offset`, and the same for Cb and Cr: what the adaptive
    /// colour transform changes the quantization parameters by.
    pub act_qp_offsets: [i8; 3],
    /// `cu_chroma_qp_offset_enabled_flag`.
    pub cu_chroma_qp_offset_enabled_flag: bool,
    /// `slice_deblocking_filter_disabled_flag` (inherited from the PPS when not overridden).
    pub slice_deblocking_filter_disabled_flag: bool,
    /// `slice_beta_offset_div2` (inherited from the PPS when not overridden).
    pub slice_beta_offset_div2: i8,
    /// `slice_tc_offset_div2` (inherited from the PPS when not overridden).
    pub slice_tc_offset_div2: i8,
    /// `slice_loop_filter_across_slices_enabled_flag` (inherited from the PPS when absent).
    pub slice_loop_filter_across_slices_enabled_flag: bool,
    /// `entry_point_offset_minus1[i] + 1`: sizes in bytes of each substream (tile or CTB row),
    /// counted in the NAL unit *including* emulation prevention bytes (§7.4.7.1).
    pub entry_point_offsets: Vec<u32>,
    /// Active inter-layer reference layer IDs for this slice (empty for base layer).
    pub active_ref_layer_ids: Vec<u8>,
    /// `poc_reset_idc` from the slice segment header extension (0 when absent).
    pub poc_reset_idc: u8,
    /// Size of the header in bytes, i.e. offset of the slice data in the RBSP.
    pub header_size: usize,
}

impl SliceHeader {
    /// What the dependent segments that follow take from it. Each of them copies it: the entry points,
    /// up to one per block, are of no use to them.
    pub(crate) fn for_dependent(mut self) -> Self {
        self.entry_point_offsets = Vec::new();
        self
    }

    /// Parses the slice segment header at the start of a slice NAL unit's RBSP.
    ///
    /// `previous` is the last independent slice segment header of the same picture, needed for
    /// dependent slice segments.
    pub fn parse(
        rbsp: &[u8],
        nal: &NalHeader,
        sets: &ParameterSets,
        previous: Option<&SliceHeader>,
    ) -> Result<Self, Error> {
        let nal_type = match nal.unit_type {
            NalUnitType::IrapSlice(t) | NalUnitType::OtherSlice(t) => t,
            _ => return Err(Error::Invalid("not a slice NAL unit")),
        };
        let mut r = BitReader::new(rbsp);
        let first_slice_segment_in_pic_flag = r.flag()?;
        let no_output_of_prior_pics_flag =
            matches!(nal.unit_type, NalUnitType::IrapSlice(_)) && r.flag()?;
        let pps_id = r.ue_max(63, "slice_pic_parameter_set_id")?;
        let (pps, sps) = sets.get(pps_id as usize)?;
        if nal.layer_id > 0 && (sps.sps_3d_extension_flag || pps.pps_3d_extension_flag) {
            return Err(Error::Unimplemented("3D-HEVC"));
        }

        let mut dependent_slice_segment_flag = false;
        let mut slice_segment_address = 0;
        if !first_slice_segment_in_pic_flag {
            if pps.dependent_slice_segments_enabled_flag {
                dependent_slice_segment_flag = r.flag()?;
            }
            let (w, h) = sps.pic_size_in_ctbs();
            let pic_size_in_ctbs = w * h;
            let bits = u32::BITS - (pic_size_in_ctbs - 1).leading_zeros(); // Ceil(Log2(PicSizeInCtbsY))
            slice_segment_address = r.bits(bits)?;
            if slice_segment_address >= pic_size_in_ctbs {
                return Err(Error::Invalid("slice_segment_address out of range"));
            }
        }

        let mut h = if dependent_slice_segment_flag {
            let prev = previous.ok_or(Error::Invalid(
                "dependent slice segment without a preceding slice",
            ))?;
            // The address was checked against this PPS's picture size.
            if u32::from(prev.slice_pic_parameter_set_id) != pps_id {
                return Err(Error::Invalid(
                    "slice segments of one picture use different parameter sets",
                ));
            }
            Self {
                first_slice_segment_in_pic_flag,
                dependent_slice_segment_flag,
                slice_segment_address,
                entry_point_offsets: Vec::new(),
                header_size: 0,
                ..prev.clone()
            }
        } else {
            r.skip(usize::from(pps.num_extra_slice_header_bits))?; // slice_reserved_flag
            let slice_type = match r.ue_max(2, "slice_type")? {
                0 => SliceType::B,
                1 => SliceType::P,
                _ => SliceType::I,
            };
            let pic_output_flag = !pps.output_flag_present_flag || r.flag()?;
            let colour_plane_id = if sps.separate_colour_plane_flag {
                match r.bits(2)? as u8 {
                    3 => return Err(Error::Invalid("colour_plane_id out of range")),
                    id => id,
                }
            } else {
                0
            };

            let vps_ext = (nal.layer_id > 0)
                .then(|| sets.vps_of(sps).and_then(|v| v.extension.as_ref()))
                .flatten();
            let mut slice_pic_order_cnt_lsb = 0;
            let mut st_rps = ShortTermRps::default();
            let mut st_rps_from_sps = false;
            let mut slice_temporal_mvp_enabled_flag = false;
            let mut long_term_refs = Vec::new();
            let mut active_ref_layer_ids = Vec::new();
            let is_idr = nal_type == 19 || nal_type == 20;
            let poc_lsb_present = !is_idr
                || (nal.layer_id > 0
                    && !vps_ext.is_some_and(|e| e.poc_lsb_not_present(nal.layer_id)));
            if poc_lsb_present {
                slice_pic_order_cnt_lsb = r.bits(u32::from(sps.log2_max_pic_order_cnt_lsb))?;
            }
            if !is_idr {
                let num_sets = sps.st_rps.len();
                st_rps_from_sps = r.flag()?;
                if st_rps_from_sps {
                    let idx = if num_sets > 1 {
                        let bits = usize::BITS - (num_sets - 1).leading_zeros();
                        r.bits(bits)? as usize
                    } else {
                        0
                    };
                    st_rps = sps
                        .st_rps
                        .get(idx)
                        .ok_or(Error::Invalid("short_term_ref_pic_set_idx out of range"))?
                        .clone();
                } else {
                    st_rps = parse_st_ref_pic_set(&mut r, num_sets, &sps.st_rps, true)?;
                }
                if sps.long_term_ref_pics_present_flag {
                    long_term_refs = parse_long_term_refs(&mut r, sps)?;
                }
                if sps.sps_temporal_mvp_enabled_flag {
                    slice_temporal_mvp_enabled_flag = r.flag()?;
                }
            }
            if let Some(ext) = vps_ext {
                let direct = ext.direct_ref_layer_ids(nal.layer_id);
                if !direct.is_empty() {
                    if ext.default_ref_layers_active_flag {
                        active_ref_layer_ids = direct.to_vec();
                    } else if r.flag()? {
                        // inter_layer_pred_enabled_flag
                        if direct.len() == 1 {
                            active_ref_layer_ids = direct.to_vec();
                        } else {
                            let bits = ceil_log2(direct.len());
                            let num_active = if ext.max_one_active_ref_layer_flag {
                                1
                            } else {
                                r.bits(bits)? as usize + 1
                            };
                            if num_active > direct.len() {
                                return Err(Error::Invalid(
                                    "num_inter_layer_ref_pics_minus1 out of range",
                                ));
                            }
                            if num_active == direct.len() {
                                active_ref_layer_ids = direct.to_vec();
                            } else {
                                active_ref_layer_ids.reserve(num_active);
                                for _ in 0..num_active {
                                    let idx = r.bits(bits)? as usize;
                                    let &ref_id = direct.get(idx).ok_or(Error::Invalid(
                                        "inter_layer_pred_layer_idc out of range",
                                    ))?;
                                    active_ref_layer_ids.push(ref_id);
                                }
                            }
                        }
                    }
                }
            }

            let (mut slice_sao_luma_flag, mut slice_sao_chroma_flag) = (false, false);
            if sps.sample_adaptive_offset_enabled_flag {
                slice_sao_luma_flag = r.flag()?;
                if sps.chroma_array_type() != 0 {
                    slice_sao_chroma_flag = r.flag()?;
                }
            }

            // Inter prediction fields of the header, coded before `slice_qp_delta` (§7.3.6.1).
            let mut num_ref_idx_l0_active_minus1 = pps.num_ref_idx_l0_default_active_minus1;
            let mut num_ref_idx_l1_active_minus1 = 0;
            let mut cabac_init_flag = false;
            let mut collocated_from_l0_flag = true;
            let mut collocated_ref_idx = 0;
            let mut five_minus_max_num_merge_cand = 0;
            let mut use_integer_mv_flag = false;
            let mut list_entry_l0 = None;
            let mut list_entry_l1 = None;
            let mut mvd_l1_zero_flag = false;
            let mut pred_weights = None;
            let mut pred_weights_l1 = None;
            if slice_type != SliceType::I {
                let is_b = slice_type == SliceType::B;
                if is_b {
                    num_ref_idx_l1_active_minus1 = pps.num_ref_idx_l1_default_active_minus1;
                }
                if r.flag()? {
                    // num_ref_idx_active_override_flag
                    num_ref_idx_l0_active_minus1 =
                        r.ue_max(14, "num_ref_idx_l0_active_minus1")? as u8;
                    if is_b {
                        num_ref_idx_l1_active_minus1 =
                            r.ue_max(14, "num_ref_idx_l1_active_minus1")? as u8;
                    }
                }
                let num_l0 = usize::from(num_ref_idx_l0_active_minus1) + 1;
                let num_l1 = if is_b {
                    usize::from(num_ref_idx_l1_active_minus1) + 1
                } else {
                    0
                };
                // NumPicTotalCurr (7-55 / F-69): short-term, long-term, active inter-layer and
                // the current picture.
                let lt_used = long_term_refs.iter().filter(|l| l.used_by_curr_pic).count();
                let with_current = pps.scc_extension.curr_pic_ref_enabled_flag;
                let total = st_rps.used_count()
                    + lt_used
                    + active_ref_layer_ids.len()
                    + usize::from(with_current);
                if pps.lists_modification_present_flag && total > 1 {
                    let bits = usize::BITS - (total - 1).leading_zeros();
                    let mut entries = |num: usize| -> Result<Option<Vec<u8>>, Error> {
                        // ref_pic_list_modification_flag_lX
                        if !r.flag()? {
                            return Ok(None);
                        }
                        (0..num)
                            .map(|_| r.bits(bits).map(|e| e as u8))
                            .collect::<Result<_, _>>()
                            .map(Some)
                    };
                    list_entry_l0 = entries(num_l0)?;
                    if is_b {
                        list_entry_l1 = entries(num_l1)?;
                    }
                }
                if is_b {
                    mvd_l1_zero_flag = r.flag()?;
                }
                if pps.cabac_init_present_flag {
                    cabac_init_flag = r.flag()?;
                }
                if slice_temporal_mvp_enabled_flag {
                    if is_b {
                        collocated_from_l0_flag = r.flag()?;
                    }
                    let num_col = if collocated_from_l0_flag {
                        num_l0
                    } else {
                        num_l1
                    };
                    if num_col > 1 {
                        collocated_ref_idx = r.ue_max(14, "collocated_ref_idx")? as u8;
                        if usize::from(collocated_ref_idx) >= num_col {
                            return Err(Error::Invalid("collocated_ref_idx out of range"));
                        }
                    }
                }
                if (pps.weighted_pred_flag && !is_b) || (pps.weighted_bipred_flag && is_b) {
                    let (mut il0_len, mut il1_len) = (0usize, 0usize);
                    if let Some(ext) = vps_ext {
                        for &ref_lid in &active_ref_layer_ids {
                            if ext.in_inter_layer0(nal.layer_id, ref_lid) {
                                il0_len += 1;
                            } else {
                                il1_len += 1;
                            }
                        }
                    }
                    let is_il_l0 = entries_without_weight(
                        0,
                        &st_rps,
                        lt_used,
                        il0_len,
                        il1_len,
                        num_l0,
                        list_entry_l0.as_deref(),
                        with_current,
                    );
                    let is_il_l1 = if is_b {
                        entries_without_weight(
                            1,
                            &st_rps,
                            lt_used,
                            il0_len,
                            il1_len,
                            num_l1,
                            list_entry_l1.as_deref(),
                            with_current,
                        )
                    } else {
                        Vec::new()
                    };
                    let (l0, l1) =
                        parse_pred_weight_table(&mut r, sps, num_l0, num_l1, &is_il_l0, &is_il_l1)?;
                    pred_weights = Some(l0);
                    if is_b {
                        pred_weights_l1 = Some(l1);
                    }
                }
                five_minus_max_num_merge_cand = r.ue_max(4, "five_minus_max_num_merge_cand")? as u8;
                use_integer_mv_flag = match sps.scc_extension.motion_vector_resolution_control_idc {
                    2 => r.flag()?,
                    idc => idc == 1,
                };
            }

            let qp_bd_offset = 6 * (i32::from(sps.bit_depth_luma) - 8);
            let init_qp = 26 + i32::from(pps.init_qp_minus26);
            let slice_qp_delta =
                r.se_range(-qp_bd_offset - init_qp, 51 - init_qp, "slice_qp_delta")? as i8;

            let (mut slice_cb_qp_offset, mut slice_cr_qp_offset) = (0, 0);
            if pps.pps_slice_chroma_qp_offsets_present_flag {
                slice_cb_qp_offset = r.se_range(-12, 12, "slice_cb_qp_offset")? as i8;
                slice_cr_qp_offset = r.se_range(-12, 12, "slice_cr_qp_offset")? as i8;
                if !(-12..=12).contains(&(pps.pps_cb_qp_offset + slice_cb_qp_offset))
                    || !(-12..=12).contains(&(pps.pps_cr_qp_offset + slice_cr_qp_offset))
                {
                    return Err(Error::Invalid("chroma QP offset out of range"));
                }
            }
            let mut act_qp_offsets = pps.scc_extension.act_qp_offsets.unwrap_or_default();
            if pps.scc_extension.slice_act_qp_offsets_present_flag {
                for offset in &mut act_qp_offsets {
                    *offset += r.se_range(-12, 12, "slice_act_qp_offset")? as i8;
                    if !(-12..=12).contains(offset) {
                        return Err(Error::Invalid(
                            "QP offset of the colour transform out of range",
                        ));
                    }
                }
            }
            let cu_chroma_qp_offset_enabled_flag =
                pps.range_extension.diff_cu_chroma_qp_offset_depth.is_some() && r.flag()?;

            let deblocking_filter_override_flag =
                pps.deblocking_filter_override_enabled_flag && r.flag()?;
            let mut slice_deblocking_filter_disabled_flag = pps.pps_deblocking_filter_disabled_flag;
            let mut slice_beta_offset_div2 = pps.pps_beta_offset_div2;
            let mut slice_tc_offset_div2 = pps.pps_tc_offset_div2;
            if deblocking_filter_override_flag {
                slice_deblocking_filter_disabled_flag = r.flag()?;
                if !slice_deblocking_filter_disabled_flag {
                    slice_beta_offset_div2 = r.se_range(-6, 6, "slice_beta_offset_div2")? as i8;
                    slice_tc_offset_div2 = r.se_range(-6, 6, "slice_tc_offset_div2")? as i8;
                }
            }
            let mut slice_loop_filter_across_slices_enabled_flag =
                pps.pps_loop_filter_across_slices_enabled_flag;
            if pps.pps_loop_filter_across_slices_enabled_flag
                && (slice_sao_luma_flag
                    || slice_sao_chroma_flag
                    || !slice_deblocking_filter_disabled_flag)
            {
                slice_loop_filter_across_slices_enabled_flag = r.flag()?;
            }

            Self {
                first_slice_segment_in_pic_flag,
                no_output_of_prior_pics_flag,
                slice_pic_parameter_set_id: pps_id as u8,
                dependent_slice_segment_flag,
                slice_segment_address,
                slice_type,
                pic_output_flag,
                colour_plane_id,
                slice_pic_order_cnt_lsb,
                st_rps,
                long_term_refs,
                st_rps_from_sps,
                slice_temporal_mvp_enabled_flag,
                num_ref_idx_l0_active_minus1,
                num_ref_idx_l1_active_minus1,
                cabac_init_flag,
                collocated_from_l0_flag,
                collocated_ref_idx,
                five_minus_max_num_merge_cand,
                use_integer_mv_flag,
                list_entry_l0,
                list_entry_l1,
                mvd_l1_zero_flag,
                pred_weights,
                pred_weights_l1,
                slice_sao_luma_flag,
                slice_sao_chroma_flag,
                slice_qp_delta,
                slice_cb_qp_offset,
                slice_cr_qp_offset,
                act_qp_offsets,
                cu_chroma_qp_offset_enabled_flag,
                slice_deblocking_filter_disabled_flag,
                slice_beta_offset_div2,
                slice_tc_offset_div2,
                slice_loop_filter_across_slices_enabled_flag,
                entry_point_offsets: Vec::new(),
                active_ref_layer_ids,
                poc_reset_idc: 0,
                header_size: 0,
            }
        };

        if pps.tiles.is_some() || pps.entropy_coding_sync_enabled_flag {
            let (w, hc) = sps.pic_size_in_ctbs();
            let max = match (&pps.tiles, pps.entropy_coding_sync_enabled_flag) {
                (None, true) => hc - 1,
                (Some(t), false) => t.num_columns * t.num_rows - 1,
                (Some(t), true) => t.num_columns * hc - 1,
                (None, false) => unreachable!(),
            };
            let n = r.ue_max(max.min(w * hc), "num_entry_point_offsets")?;
            if n > 0 {
                let offset_len = r.ue_max(31, "offset_len_minus1")? + 1;
                h.entry_point_offsets = (0..n)
                    .map(|_| r.bits(offset_len).map(|v| v.saturating_add(1)))
                    .collect::<Result<_, _>>()?;
            }
        }

        if pps.slice_segment_header_extension_present_flag {
            let len = r.ue_max(256, "slice_segment_header_extension_length")? as usize;
            let ext_start = r.position();
            let ext_bits = len * 8;
            if ext_bits > r.bits_left() {
                return Err(Error::UnexpectedEof);
            }
            let ext_end = ext_start + ext_bits;
            if pps.poc_reset_info_present_flag && len > 0 {
                let poc_reset_idc = r.bits(2)? as u8;
                h.poc_reset_idc = poc_reset_idc;
                if poc_reset_idc != 0 && r.position() + 6 <= ext_end {
                    r.bits(6)?; // poc_reset_period_id
                    if poc_reset_idc == 3
                        && r.position() + 1 + usize::from(sps.log2_max_pic_order_cnt_lsb) <= ext_end
                    {
                        r.flag()?; // full_poc_reset_flag
                        r.bits(u32::from(sps.log2_max_pic_order_cnt_lsb))?; // poc_lsb_val
                    }
                }
            }
            r.skip(ext_end - r.position())?;
        }

        // byte_alignment(): a one bit, then zero bits up to the byte boundary.
        r.rbsp_trailing_bits()
            .map_err(|_| Error::Invalid("bad slice header byte alignment"))?;
        h.header_size = r.position() / 8;
        Ok(h)
    }

    /// `SliceQpY = 26 + init_qp_minus26 + slice_qp_delta`.
    pub fn slice_qp_y(&self, sets: &ParameterSets) -> Result<i32, Error> {
        let (pps, _) = sets.get(usize::from(self.slice_pic_parameter_set_id))?;
        Ok(26 + i32::from(pps.init_qp_minus26) + i32::from(self.slice_qp_delta))
    }
}

/// Skips the long-term reference picture part of a slice header and returns how many pictures
/// it adds to the current reference picture set.
/// A long-term reference picture of the slice (§7.4.7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct LongTermRef {
    /// `PocLsbLt`.
    pub poc_lsb: u32,
    /// `DeltaPocMsbCycleLt`, when `delta_poc_msb_present_flag` is set: the picture is then
    /// identified by its full POC, otherwise by the LSBs of its POC.
    pub delta_poc_msb_cycle: Option<u32>,
    /// `UsedByCurrPicLt`.
    pub used_by_curr_pic: bool,
}

impl LongTermRef {
    /// The full POC of the picture when its MSBs are coded (8-5), otherwise its POC LSBs.
    pub fn poc(&self, curr_poc: i32, slice_poc_lsb: u32, log2_max_poc_lsb: u8) -> i32 {
        match self.delta_poc_msb_cycle {
            Some(cycle) => {
                // Computed in i64: a forged cycle overflows i32; the POC then just wraps.
                (i64::from(curr_poc)
                    - i64::from(cycle) * (1i64 << log2_max_poc_lsb)
                    - (i64::from(slice_poc_lsb) - i64::from(self.poc_lsb))) as i32
            }
            None => self.poc_lsb as i32,
        }
    }
}

/// The long-term reference pictures of a slice header (§7.3.6.1).
fn parse_long_term_refs(
    r: &mut BitReader<'_>,
    sps: &crate::params::Sps,
) -> Result<Vec<LongTermRef>, Error> {
    let num_lt_sps = u32::from(sps.num_long_term_ref_pics_sps);
    let num_long_term_sps = if num_lt_sps > 0 {
        r.ue_max(num_lt_sps, "num_long_term_sps")?
    } else {
        0
    };
    let num_long_term_pics = r.ue_max(32, "num_long_term_pics")?;
    let mut refs = Vec::new();
    let mut cycle = 0u32;
    for i in 0..num_long_term_sps + num_long_term_pics {
        let (poc_lsb, used_by_curr_pic) = if i < num_long_term_sps {
            let idx = if num_lt_sps > 1 {
                r.bits(u32::BITS - (num_lt_sps - 1).leading_zeros())? as usize
            } else {
                0
            };
            *sps.lt_ref_pics_sps
                .get(idx)
                .ok_or(Error::Invalid("lt_idx_sps out of range"))?
        } else {
            let lsb = r.bits(u32::from(sps.log2_max_pic_order_cnt_lsb))?;
            (lsb, r.flag()?)
        };
        // DeltaPocMsbCycleLt accumulates, restarting with the slice's own entries (7-52).
        if i == 0 || i == num_long_term_sps {
            cycle = 0;
        }
        let delta_poc_msb_cycle = if r.flag()? {
            cycle = cycle.saturating_add(r.ue_max(1 << 16, "delta_poc_msb_cycle_lt")?);
            Some(cycle)
        } else {
            None
        };
        refs.push(LongTermRef {
            poc_lsb,
            delta_poc_msb_cycle,
            used_by_curr_pic,
        });
    }
    Ok(refs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nal::NalUnit;
    use crate::params::tests::small_sps;
    use crate::params::{ShortTermRefPic, Tiles};
    use crate::testutil::BitWriter;

    /// SPS from the params tests (2×2 CTBs of 32, one short-term RPS, SAO on) and a PPS with
    /// dependent slices, slice-level chroma QP offsets and deblocking override.
    fn sets() -> ParameterSets {
        let mut w = BitWriter::default();
        w.ue(0)
            .ue(0)
            .bit(true)
            .bit(false)
            .bits(0, 3)
            .bit(true)
            .bit(true);
        w.ue(0).ue(0).se(0).bit(false).bit(false).bit(false);
        w.se(0).se(0).bit(true).bit(false).bit(false).bit(false);
        w.bit(false).bit(false); // no tiles, no WPP
        w.bit(true).bit(true).bit(true).bit(false).se(1).se(-1);
        w.bit(false).bit(false).ue(0).bit(false).bit(false);
        let pps = w.finish();

        let mut sets = ParameterSets::default();
        for (t, rbsp) in [(33u8, small_sps()), (34, pps)] {
            let mut nal = vec![t << 1, 1];
            nal.extend_from_slice(&rbsp);
            sets.add(&NalUnit::parse(&nal).unwrap()).unwrap();
        }
        sets
    }

    fn cra() -> NalHeader {
        NalHeader::parse(&[21 << 1, 1]).unwrap()
    }

    fn cra_slice() -> Vec<u8> {
        let mut w = BitWriter::default();
        w.bit(true).bit(false).ue(0).ue(2); // first, no_output, pps 0, I slice
        w.bits(5, 8); // slice_pic_order_cnt_lsb
        // st_ref_pic_set coded in the slice, predicted from SPS set 0 (which has 1 picture).
        w.bit(false).bit(true).ue(0).bit(false).ue(0);
        w.bit(true).bit(false).bit(false);
        w.bit(true).bit(false); // SAO luma on, chroma off
        w.se(-3).se(2).se(-1); // slice_qp_delta, cb, cr offsets
        w.bit(true).bit(false).se(3).se(-2); // deblocking override
        w.bit(false); // slice_loop_filter_across_slices_enabled_flag
        w.finish()
    }

    #[test]
    fn independent_cra_slice() {
        let sets = sets();
        let h = SliceHeader::parse(&cra_slice(), &cra(), &sets, None).unwrap();
        assert_eq!(h.slice_type, SliceType::I);
        assert_eq!(h.slice_pic_order_cnt_lsb, 5);
        assert!(h.slice_sao_luma_flag && !h.slice_sao_chroma_flag);
        assert_eq!(h.slice_qp_delta, -3);
        assert_eq!(h.slice_qp_y(&sets), Ok(23));
        assert_eq!((h.slice_cb_qp_offset, h.slice_cr_qp_offset), (2, -1));
        assert_eq!((h.slice_beta_offset_div2, h.slice_tc_offset_div2), (3, -2));
        assert!(!h.slice_loop_filter_across_slices_enabled_flag);
        assert_eq!(h.header_size, cra_slice().len());
    }

    #[test]
    fn dependent_slice_copies_previous_header() {
        let sets = sets();
        let mut first = SliceHeader::parse(&cra_slice(), &cra(), &sets, None).unwrap();
        first.entry_point_offsets = vec![1]; // Only the slice data after it starts there.
        let mut w = BitWriter::default();
        w.bit(false).bit(false).ue(0).bit(true).bits(3, 2); // not first, dependent, address 3
        let h = SliceHeader::parse(&w.finish(), &cra(), &sets, Some(&first)).unwrap();
        assert!(h.dependent_slice_segment_flag && !h.first_slice_segment_in_pic_flag);
        assert_eq!(h.slice_segment_address, 3);
        assert_eq!(h.entry_point_offsets, []);
        assert_eq!(h.slice_qp_delta, -3);
        assert_eq!(h.slice_beta_offset_div2, 3);
        assert!(SliceHeader::parse(&w.finish(), &cra(), &sets, None).is_err());
    }

    #[test]
    fn rejects_bad_slice_addresses() {
        let sets = sets();
        let mut w = BitWriter::default();
        w.bit(false).bit(false).ue(0).bit(false).bits(3, 2).ue(2); // address 3 is valid...
        assert!(SliceHeader::parse(&w.finish(), &cra(), &sets, None).is_err()); // ...but header truncated
    }

    #[test]
    fn parses_p_slice_header() {
        let sets = sets();
        let pps = sets.pps[0].as_ref().unwrap();
        assert!(pps.cabac_init_present_flag && !pps.lists_modification_present_flag);
        let mut w = BitWriter::default();
        w.bit(true).bit(false).ue(0).ue(1); // first, no_output, pps 0, P slice
        w.bits(7, 8); // slice_pic_order_cnt_lsb
        // RPS coded in the slice, predicted from the SPS set: one negative picture at -2.
        w.bit(false).bit(true).ue(0).bit(true).ue(0);
        w.bit(true).bit(false).bit(false);
        w.bit(true).bit(false); // SAO luma on, chroma off
        w.bit(true).ue(1); // num_ref_idx_active_override_flag, l0 active minus1
        w.bit(true); // cabac_init_flag
        w.ue(2); // five_minus_max_num_merge_cand
        w.se(0).se(0).se(0); // slice_qp_delta, cb, cr offsets
        w.bit(false); // deblocking override
        w.bit(false); // slice_loop_filter_across_slices_enabled_flag
        let h = SliceHeader::parse(&w.finish(), &cra(), &sets, None).unwrap();
        assert_eq!(h.slice_type, SliceType::P);
        assert_eq!(h.slice_pic_order_cnt_lsb, 7);
        assert_eq!(h.st_rps.negative.len(), 1);
        assert_eq!(h.st_rps.negative[0].delta_poc, -2);
        assert!(h.st_rps.negative[0].used_by_curr_pic);
        assert_eq!(h.st_rps.used_count(), 1);
        assert!(!h.st_rps_from_sps);
        assert_eq!(h.num_ref_idx_l0_active_minus1, 1);
        assert!(h.cabac_init_flag);
        assert_eq!(h.five_minus_max_num_merge_cand, 2);
        assert!(!h.slice_temporal_mvp_enabled_flag);
        assert!(h.list_entry_l0.is_none());
    }

    /// The VPS of two layers and, for both, an SPS and a PPS whose slices may have an extension
    /// that resets the POC.
    fn layer_sets() -> ParameterSets {
        let vps_rbsp = crate::params::tests::mv_hevc_vps(64, 48, false);
        let mut sets = ParameterSets::default();
        let mut vps_nal = vec![32u8 << 1, 1];
        vps_nal.extend_from_slice(&vps_rbsp);
        sets.add(&NalUnit::parse(&vps_nal).unwrap()).unwrap();

        let mut sps_nal = vec![33u8 << 1, 1];
        sps_nal.extend_from_slice(&small_sps());
        sets.add(&NalUnit::parse(&sps_nal).unwrap()).unwrap();

        let mut w = BitWriter::default();
        w.ue(0)
            .ue(0)
            .bit(false)
            .bit(false)
            .bits(0, 3)
            .bit(false)
            .bit(false);
        w.ue(0).ue(0).se(0).bit(false).bit(false).bit(false);
        w.se(0).se(0).bit(false).bit(false).bit(false).bit(false);
        w.bit(false).bit(false).bit(false).bit(false);
        w.bit(false).bit(false).ue(0).bit(true); // slice_header_ext=1
        w.bit(true).bit(false).bit(true).bits(0, 6); // pps_multilayer_extension=1
        w.bit(true); // poc_reset_info_present_flag=1
        let mut pps_nal = vec![34u8 << 1, 1];
        pps_nal.extend_from_slice(&w.finish());
        sets.add(&NalUnit::parse(&pps_nal).unwrap()).unwrap();
        sets
    }

    #[test]
    fn parses_multilayer_idr_and_poc_reset() {
        let sets = layer_sets();
        // Layer-1 IDR_W_RADL (type 19, layer_id 1).
        let hdr = NalHeader::parse(&[(19 << 1), (1 << 3) | 1]).unwrap();
        let mut w = BitWriter::default();
        w.bit(true).bit(false).ue(0).ue(1); // first, no_output, pps 0, P slice
        w.bits(0, 8); // slice_pic_order_cnt_lsb (present on layer_id > 0 even for IDR!)
        w.bit(true); // inter_layer_pred_enabled_flag = 1 (direct ref layer = [0])
        w.bit(false).bit(false); // SAO luma/chroma off
        w.bit(false); // num_ref_idx_active_override_flag
        w.ue(0); // five_minus_max_num_merge_cand
        w.se(0); // slice_qp_delta
        // slice_segment_header_extension: 1 byte with poc_reset_idc=2, period_id=5
        w.ue(1).bits(2, 2).bits(5, 6);
        let h = SliceHeader::parse(&w.finish(), &hdr, &sets, None).unwrap();
        assert_eq!(h.slice_type, SliceType::P);
        assert_eq!(h.active_ref_layer_ids, vec![0]);
        assert_eq!(h.poc_reset_idc, 2);
    }

    #[test]
    fn a_layer_chooses_among_its_reference_layers() {
        let mut sets = layer_sets();
        // Three references, of which the second one is on the other side of the base view.
        let extension = sets.vps[0].as_mut().unwrap().extension.as_mut().unwrap();
        extension.layer_ids = vec![0, 1, 2, 3];
        extension.view_order_idx = vec![0, 1, 2, 3];
        extension.view_ids = vec![0, 3, 1, 2];
        extension.direct_ref_layers = vec![vec![], vec![0], vec![0], vec![0, 1, 2]];
        extension.poc_lsb_not_present = vec![false; 4];
        sets.pps[0].as_mut().unwrap().weighted_pred_flag = true;
        let hdr = NalHeader::parse(&[19 << 1, (3 << 3) | 1]).unwrap();
        let parse = |num_active: u32, layers: &[u32]| {
            let mut w = BitWriter::default();
            w.bit(true).bit(false).ue(0).ue(1).bits(0, 8); // P slice
            w.bit(true).bits(num_active - 1, 2); // inter_layer_pred_enabled_flag
            for &layer in layers {
                w.bits(layer, 2); // inter_layer_pred_layer_idc
            }
            w.bit(false).bit(false).bit(true).ue(num_active - 1); // SAO, active references
            w.ue(0).se(0); // Weights: only denominators, no flag for a picture of another layer.
            w.ue(3).se(-5).ue(0); // merge candidates, QP, extension
            SliceHeader::parse(&w.finish(), &hdr, &sets, None)
        };
        for (num_active, layers, expected) in [
            (3, &[][..], &[0, 1, 2][..]),
            (2, &[0, 2], &[0, 2]),
            (2, &[1, 2], &[1, 2]),
            (1, &[1], &[1]),
        ] {
            let h = parse(num_active, layers).unwrap();
            assert_eq!(h.active_ref_layer_ids, expected);
            assert_eq!((h.five_minus_max_num_merge_cand, h.slice_qp_delta), (3, -5));
        }
        assert!(parse(4, &[]).is_err());
        assert!(parse(1, &[3]).is_err());
    }

    /// The fields of a CRA slice whose values the tests below change.
    #[derive(Default)]
    struct Cra {
        /// `short_term_ref_pic_set_idx` and its size in bits.
        rps: Option<(u32, u32)>,
        qp_delta: i32,
        chroma_qp: (i32, i32),
        entry_points: Vec<u32>,
        extension: Vec<u8>,
    }

    impl Cra {
        fn parse(&self, sets: &ParameterSets) -> Result<SliceHeader, Error> {
            let pps = sets.pps[0].as_ref().unwrap();
            let mut w = BitWriter::default();
            w.bit(true).bit(false).ue(0).ue(2).bits(5, 8);
            w.bit(self.rps.is_some());
            if let Some((idx, bits)) = self.rps {
                w.bits(idx, bits);
            } else {
                w.bit(false).ue(0).ue(0);
            }
            w.bit(false).bit(false); // SAO
            w.se(self.qp_delta)
                .se(self.chroma_qp.0)
                .se(self.chroma_qp.1);
            w.bit(false).bit(true); // deblocking override, filter across slices
            if pps.tiles.is_some() || pps.entropy_coding_sync_enabled_flag {
                w.ue(self.entry_points.len() as u32);
                if !self.entry_points.is_empty() {
                    w.ue(7); // offsets of 8 bits
                }
                for offset in &self.entry_points {
                    w.bits(offset - 1, 8);
                }
            }
            if pps.slice_segment_header_extension_present_flag {
                w.ue(self.extension.len() as u32);
                for &byte in &self.extension {
                    w.bits(byte.into(), 8);
                }
            }
            let data = w.finish();
            let header = SliceHeader::parse(&data, &cra(), sets, None)?;
            assert_eq!(header.header_size, data.len());
            Ok(header)
        }
    }

    #[test]
    fn a_slice_names_a_reference_set_of_the_sps() {
        let mut sets = sets();
        let distances = |sets: &mut ParameterSets, count: i32| {
            let set = |i: i32| ShortTermRps {
                negative: vec![ShortTermRefPic {
                    delta_poc: -i,
                    used_by_curr_pic: true,
                }],
                positive: vec![],
            };
            sets.sps[0].as_mut().unwrap().st_rps = (1..=count).map(set).collect();
        };
        for (count, idx, bits) in [(1, 0, 0), (2, 1, 1), (3, 2, 2), (5, 4, 3)] {
            distances(&mut sets, count);
            let rps = Some((idx, bits));
            let h = Cra {
                rps,
                ..Cra::default()
            }
            .parse(&sets)
            .unwrap();
            assert!(h.st_rps_from_sps);
            assert_eq!(h.st_rps.negative[0].delta_poc, -count);
        }
        let rps = Some((5, 3));
        assert!(
            Cra {
                rps,
                ..Cra::default()
            }
            .parse(&sets)
            .is_err()
        );
    }

    #[test]
    fn slice_qps_are_accepted_up_to_their_limit() {
        let mut sets = sets();
        let init_qp = 26 + i32::from(sets.pps[0].as_ref().unwrap().init_qp_minus26);
        let qp = |qp: i32| {
            let qp_delta = qp - init_qp;
            Cra {
                qp_delta,
                ..Cra::default()
            }
            .parse(&sets)
            .is_ok()
        };
        assert!(qp(0) && qp(51) && !qp(-1) && !qp(52));
        // The offsets of the PPS and of the slice are added, for each component.
        let pps = sets.pps[0].as_mut().unwrap();
        (pps.pps_cb_qp_offset, pps.pps_cr_qp_offset) = (8, -8);
        let chroma = |chroma_qp| {
            Cra {
                chroma_qp,
                ..Cra::default()
            }
            .parse(&sets)
            .is_ok()
        };
        assert!(chroma((4, -4)) && !chroma((5, 0)) && !chroma((0, -5)));
    }

    #[test]
    fn entry_points_are_limited_by_the_tiles_and_rows() {
        // The picture has 2×2 coding tree blocks.
        let tiles = |num_columns, num_rows| Tiles {
            column_widths: None,
            row_heights: None,
            num_columns,
            num_rows,
            loop_filter_across_tiles_enabled_flag: true,
        };
        for (tiles, wavefront, max) in [
            (None, true, 1),
            (Some(tiles(2, 1)), false, 1),
            (Some(tiles(1, 2)), true, 1),
            (Some(tiles(2, 1)), true, 3),
        ] {
            let mut sets = sets();
            let pps = sets.pps[0].as_mut().unwrap();
            (pps.tiles, pps.entropy_coding_sync_enabled_flag) = (tiles, wavefront);
            for count in 0..=max + 1 {
                let entry_points: Vec<u32> = (100..100 + count).collect();
                let h = Cra {
                    entry_points: entry_points.clone(),
                    ..Cra::default()
                }
                .parse(&sets);
                match h {
                    Ok(h) if count <= max => assert_eq!(h.entry_point_offsets, entry_points),
                    h => assert!(count > max && h.is_err()),
                }
            }
        }
    }

    #[test]
    fn the_header_ends_after_its_extension() {
        let mut sets = sets();
        let mut parse = |poc_reset, extension: &[u8]| {
            let pps = sets.pps[0].as_mut().unwrap();
            pps.slice_segment_header_extension_present_flag = true;
            pps.poc_reset_info_present_flag = poc_reset;
            let extension = extension.to_vec();
            Cra {
                extension,
                ..Cra::default()
            }
            .parse(&sets)
            .unwrap()
            .poc_reset_idc
        };
        for (extension, poc_reset_idc) in [
            (&[][..], 0),
            (&[0x3F], 0),
            (&[0x85], 2),
            // A full reset sends the POC bits too, here in more bytes than the extension has.
            (&[0xC5, 0xFF], 3),
            (&[0xC5, 0xFF, 0xFF], 3),
        ] {
            assert_eq!(parse(true, extension), poc_reset_idc);
            assert_eq!(parse(false, extension), 0);
        }
    }

    #[test]
    fn weights_are_accepted_up_to_their_limit() {
        let mut sps = Sps::parse(&small_sps()).unwrap();
        (sps.bit_depth_luma, sps.bit_depth_chroma) = (10, 10);
        let mut offsets = |high, luma, chroma| {
            sps.range_extension.high_precision_offsets_enabled_flag = high;
            let mut w = BitWriter::default();
            w.ue(0).se(0).bit(true).bit(true); // denominators, flags
            w.se(0).se(luma).se(0).se(chroma).se(0).se(0);
            let data = w.finish();
            let (l0, _) =
                parse_pred_weight_table(&mut BitReader::new(&data), &sps, 1, 0, &[], &[])?;
            Ok::<_, Error>(l0[0].offset)
        };
        // Eight bits scaled to the bit depth, or all the bits of the samples.
        for (high, max, scale) in [(false, 128, 4), (true, 512, 1)] {
            let lowest = offsets(high, -max, -4 * max).unwrap();
            assert_eq!(lowest, [-max * scale, -max * scale, 0]);
            let highest = offsets(high, max - 1, 4 * max - 1).unwrap();
            assert_eq!(highest, [(max - 1) * scale, (max - 1) * scale, 0]);
            for (luma, chroma) in [(-max - 1, 0), (max, 0), (0, -4 * max - 1), (0, 4 * max)] {
                assert!(offsets(high, luma, chroma).is_err());
            }
        }
    }

    #[test]
    fn pictures_of_other_layers_have_no_weights() {
        let pic = |used_by_curr_pic| ShortTermRefPic {
            delta_poc: 1,
            used_by_curr_pic,
        };
        let rps = ShortTermRps {
            negative: vec![pic(true), pic(false), pic(true)],
            positive: vec![pic(true)],
        };
        // Two pictures before, one after, a long-term one, one and two of other layers.
        let flags = |list, count, entries| {
            entries_without_weight(list, &rps, 1, 1, 2, count, entries, false)
        };
        let (f, t) = (false, true);
        assert_eq!(flags(0, 8, None), [f, f, t, f, f, t, t, f]);
        assert_eq!(flags(1, 8, None), [f, t, t, f, f, f, t, f]);
        assert_eq!(flags(0, 3, Some(&[2, 0, 2])), [t, f, t]);
        assert_eq!(flags(0, 4, Some(&[6, 3, 5, 1])), [t, f, t, f]);
        assert_eq!(entries_without_weight(0, &rps, 0, 0, 0, 3, None, false), []);
        assert_eq!(
            entries_without_weight(0, &rps, 0, 0, 1, 4, None, false),
            [f, f, f, t]
        );
        assert_eq!(
            entries_without_weight(0, &rps, 0, 1, 0, 4, None, false),
            [f, f, t, f]
        );
    }

    #[test]
    fn long_term_pictures_of_the_sps_and_of_the_slice() {
        let mut sps = Sps::parse(&small_sps()).unwrap();
        sps.lt_ref_pics_sps = vec![(10, true), (11, false), (12, true)];
        sps.num_long_term_ref_pics_sps = 3;
        let mut w = BitWriter::default();
        w.ue(2).ue(3);
        w.bits(2, 2).bit(true).ue(1);
        w.bits(1, 2).bit(true).ue(2); // cycles add up: 1 + 2
        w.bits(7, 8).bit(true).bit(true).ue(5); // and start again with those of the slice
        w.bits(8, 8).bit(true).bit(true).ue(1);
        w.bits(9, 8).bit(false).bit(false);
        let data = w.finish();
        let refs = parse_long_term_refs(&mut BitReader::new(&data), &sps).unwrap();
        let refs: Vec<_> = refs
            .iter()
            .map(|r| (r.poc_lsb, r.used_by_curr_pic, r.delta_poc_msb_cycle))
            .collect();
        assert_eq!(
            refs,
            [
                (12, true, Some(1)),
                (11, false, Some(3)),
                (7, true, Some(5)),
                (8, true, Some(6)),
                (9, false, None)
            ]
        );
        // The index of the only picture of the SPS is not sent.
        sps.lt_ref_pics_sps.truncate(1);
        sps.num_long_term_ref_pics_sps = 1;
        let data = BitWriter::default().ue(1).ue(0).bit(true).ue(4).finish();
        let refs = parse_long_term_refs(&mut BitReader::new(&data), &sps).unwrap();
        assert_eq!(
            (refs[0].poc_lsb, refs[0].delta_poc_msb_cycle),
            (10, Some(4))
        );
    }
}

#[cfg(test)]
mod long_term_tests {
    use super::LongTermRef;

    #[test]
    fn long_term_poc_from_msb_cycle() {
        let lt = |cycle| LongTermRef {
            poc_lsb: 3,
            delta_poc_msb_cycle: cycle,
            used_by_curr_pic: true,
        };
        // MaxPicOrderCntLsb 16, current POC 37 (LSB 5): one cycle back, LSB 3 is POC 19.
        assert_eq!(lt(Some(1)).poc(37, 5, 4), 19);
        assert_eq!(lt(Some(0)).poc(37, 5, 4), 35);
        // Without MSBs, only the LSBs identify the picture.
        assert_eq!(lt(None).poc(37, 5, 4), 3);
        // A forged cycle of 65536 with 16-bit LSBs overflows i32: it must wrap, not panic.
        assert_eq!(lt(Some(1 << 16)).poc(37, 5, 16), 37 - 2);
    }
}
