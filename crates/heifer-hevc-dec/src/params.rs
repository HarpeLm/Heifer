//! Parameter sets: VPS (§7.3.2.1), SPS (§7.3.2.2) and PPS (§7.3.2.3) of ITU-T H.265.
//!
//! Field names follow the specification so they can be looked up directly.
//! Syntax that only matters for video (reference picture sets, HRD, timing) is parsed
//! so that the following fields can be reached, but only kept where it may be useful.

use crate::Error;
use crate::bitreader::BitReader;

/// `profile_tier_level()` (§7.3.3), general part only.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProfileTierLevel {
    /// `general_profile_space`.
    pub general_profile_space: u8,
    /// `general_tier_flag`.
    pub general_tier_flag: bool,
    /// `general_profile_idc` (1 = Main, 2 = Main 10, 3 = Main Still Picture, 4 = Range Extensions).
    pub general_profile_idc: u8,
    /// `general_profile_compatibility_flag[j]`, bit `31 - j`.
    pub general_profile_compatibility_flags: u32,
    /// `general_level_idc` (30 × level number, e.g. 186 = level 6.2).
    pub general_level_idc: u8,
}

fn profile_tier_level(
    r: &mut BitReader<'_>,
    profile_present: bool,
    max_sub_layers_minus1: u32,
) -> Result<ProfileTierLevel, Error> {
    let mut ptl = ProfileTierLevel::default();
    if profile_present {
        ptl.general_profile_space = r.bits(2)? as u8;
        ptl.general_tier_flag = r.flag()?;
        ptl.general_profile_idc = r.bits(5)? as u8;
        ptl.general_profile_compatibility_flags = r.bits(32)?;
        // progressive, interlaced, non_packed, frame_only + 43 constraint bits + 1 bit.
        r.skip(4 + 43 + 1)?;
    }
    ptl.general_level_idc = r.bits(8)? as u8;
    let mut profile_present_flags = [false; 8];
    let mut level_present_flags = [false; 8];
    for i in 0..max_sub_layers_minus1 as usize {
        profile_present_flags[i] = r.flag()?;
        level_present_flags[i] = r.flag()?;
    }
    if max_sub_layers_minus1 > 0 {
        r.skip(2 * (8 - max_sub_layers_minus1 as usize))?; // reserved_zero_2bits
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if profile_present_flags[i] {
            r.skip(88)?;
        }
        if level_present_flags[i] {
            r.skip(8)?;
        }
    }
    Ok(ptl)
}

/// Representation format of a layer in a multi-layer VPS (`rep_format()`, §F.7.3.2.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepFormat {
    /// `pic_width_vps_in_luma_samples`.
    pub pic_width_in_luma_samples: u32,
    /// `pic_height_vps_in_luma_samples`.
    pub pic_height_in_luma_samples: u32,
    /// `chroma_format_vps_idc`.
    pub chroma_format_idc: u8,
    /// `separate_colour_plane_vps_flag`.
    pub separate_colour_plane_flag: bool,
    /// `bit_depth_vps_luma_minus8 + 8`.
    pub bit_depth_luma: u8,
    /// `bit_depth_vps_chroma_minus8 + 8`.
    pub bit_depth_chroma: u8,
    /// Conformance window `[left, right, top, bottom]`, in chroma sample units.
    pub conf_win_offsets: [u32; 4],
}

/// Multi-layer extension of a VPS (`vps_extension()`, §F.7.3.2.1.1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VpsExtension {
    /// `layer_id_in_nuh[0..=MaxLayersMinus1]`.
    pub layer_ids: Vec<u8>,
    /// `ViewOrderIdx` for each layer index `0..=MaxLayersMinus1`.
    pub view_order_idx: Vec<u16>,
    /// `view_id_val[view_order_idx]` (or `layer_id` when `view_id_len == 0`).
    pub view_ids: Vec<u16>,
    /// For each layer index `i`, the `layer_id`s of its direct reference layers.
    pub direct_ref_layers: Vec<Vec<u8>>,
    /// `default_ref_layers_active_flag`.
    pub default_ref_layers_active_flag: bool,
    /// `max_one_active_ref_layer_flag`.
    pub max_one_active_ref_layer_flag: bool,
    /// `vps_poc_lsb_aligned_flag`.
    pub vps_poc_lsb_aligned_flag: bool,
    /// `poc_lsb_not_present_flag` indexed by layer index.
    pub poc_lsb_not_present: Vec<bool>,
    /// Representation formats signalled in `vps_extension()`.
    pub rep_formats: Vec<RepFormat>,
    /// Index into `rep_formats` for each layer index.
    pub layer_rep_format_idx: Vec<usize>,
    /// `sub_layers_vps_max_minus1` for each layer index.
    pub sub_layers_max_minus1: Vec<u8>,
    /// `AuxId` for each layer index: 0 for a picture, 1 for its alpha plane, 2 for its depth map.
    pub aux_ids: Vec<u8>,
    /// `DepthLayerFlag` for each layer index: the depth maps of 3D-HEVC.
    pub depth_layers: Vec<bool>,
}

impl VpsExtension {
    /// Index of `layer_id` in `self.layer_ids`.
    pub fn layer_idx(&self, layer_id: u8) -> Option<usize> {
        self.layer_ids.iter().position(|&id| id == layer_id)
    }

    /// Direct reference layer IDs for `layer_id`.
    pub fn direct_ref_layer_ids(&self, layer_id: u8) -> &[u8] {
        self.layer_idx(layer_id)
            .and_then(|i| self.direct_ref_layers.get(i))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// `ViewOrderIdx` of `layer_id` (0 when absent).
    pub fn view_order_of(&self, layer_id: u8) -> u16 {
        self.layer_idx(layer_id)
            .and_then(|i| self.view_order_idx.get(i).copied())
            .unwrap_or(0)
    }

    /// `ViewId` of `layer_id` (falls back to `layer_id` when absent).
    pub fn view_id_of(&self, layer_id: u8) -> u16 {
        let Some(idx) = self.layer_idx(layer_id) else {
            return u16::from(layer_id);
        };
        let order = self.view_order_idx.get(idx).copied().unwrap_or(0) as usize;
        self.view_ids
            .get(order)
            .copied()
            .unwrap_or(u16::from(layer_id))
    }

    /// The layer that holds the alpha plane of the base one.
    pub fn alpha_layer(&self) -> Option<u8> {
        let view = self.view_order_of(0);
        (self.layer_ids.iter().zip(&self.aux_ids))
            .find(|&(&id, &aux)| aux == 1 && self.view_order_of(id) == view)
            .map(|(&id, _)| id)
    }

    /// The first layer of each view, without the alpha planes and depth maps: the base layer comes
    /// first.
    pub fn view_layers(&self) -> Vec<u8> {
        let mut views = Vec::new();
        let mut layers = Vec::new();
        for (i, &id) in self.layer_ids.iter().enumerate() {
            let view = self.view_order_idx[i];
            if self.aux_ids[i] == 0 && !self.depth_layers[i] && !views.contains(&view) {
                views.push(view);
                layers.push(id);
            }
        }
        layers
    }

    /// Whether the picture of `reference`, a direct reference layer of `layer_id`, belongs to
    /// `RefPicSetInterLayer0` rather than `RefPicSetInterLayer1` (§G.8.1.3): the values of ViewId
    /// tell, not the order in which the views are coded.
    pub(crate) fn in_inter_layer0(&self, layer_id: u8, reference: u8) -> bool {
        let view = |id| self.view_id_of(id);
        let (current, base, reference) = (view(layer_id), view(0), view(reference));
        (current <= base && current <= reference) || (current >= base && current >= reference)
    }

    /// `poc_lsb_not_present_flag` for `layer_id`.
    pub fn poc_lsb_not_present(&self, layer_id: u8) -> bool {
        self.layer_idx(layer_id)
            .and_then(|i| self.poc_lsb_not_present.get(i).copied())
            .unwrap_or(false)
    }

    /// Active [`RepFormat`] for `layer_id`.
    pub fn rep_format_for_layer(&self, layer_id: u8) -> Option<&RepFormat> {
        let idx = self.layer_idx(layer_id)?;
        let rf_idx = *self.layer_rep_format_idx.get(idx)?;
        self.rep_formats.get(rf_idx)
    }
}

fn ceil_log2(n: usize) -> u32 {
    if n <= 1 {
        0
    } else {
        usize::BITS - (n - 1).leading_zeros()
    }
}

fn parse_rep_format(r: &mut BitReader<'_>, prev: Option<&RepFormat>) -> Result<RepFormat, Error> {
    let pic_width_in_luma_samples = r.bits(16)?;
    let pic_height_in_luma_samples = r.bits(16)?;
    if pic_width_in_luma_samples == 0 || pic_height_in_luma_samples == 0 {
        return Err(Error::Invalid("rep_format picture size is 0"));
    }
    let chroma_and_bd_present = r.flag()?;
    let (chroma_format_idc, separate_colour_plane_flag, bit_depth_luma, bit_depth_chroma) =
        if chroma_and_bd_present {
            let cf = r.bits(2)? as u8;
            let sep = cf == 3 && r.flag()?;
            let (bd_y, bd_c) = (r.bits(4)? as u8 + 8, r.bits(4)? as u8 + 8);
            if bd_y.max(bd_c) > 16 {
                return Err(Error::Invalid("rep_format bit depth out of range"));
            }
            (cf, sep, bd_y, bd_c)
        } else if let Some(p) = prev {
            (
                p.chroma_format_idc,
                p.separate_colour_plane_flag,
                p.bit_depth_luma,
                p.bit_depth_chroma,
            )
        } else {
            return Err(Error::Invalid(
                "rep_format[0] must specify chroma format and bit depth",
            ));
        };
    let mut conf_win_offsets = [0u32; 4];
    if r.flag()? {
        for o in &mut conf_win_offsets {
            *o = r.ue()?;
        }
    }
    Ok(RepFormat {
        pic_width_in_luma_samples,
        pic_height_in_luma_samples,
        chroma_format_idc,
        separate_colour_plane_flag,
        bit_depth_luma,
        bit_depth_chroma,
        conf_win_offsets,
    })
}

#[allow(clippy::too_many_arguments)]
fn parse_vps_extension(
    r: &mut BitReader<'_>,
    base_layer_internal_flag: bool,
    vps_max_layers_minus1: u8,
    max_sub_layers_minus1: u32,
    vps_num_layer_sets_minus1: usize,
    layer_id_included: &[Vec<bool>],
) -> Result<VpsExtension, Error> {
    // §7.4.3.1: MaxLayersMinus1 = Min(62, vps_max_layers_minus1).
    let max_layers_minus1 = usize::from(vps_max_layers_minus1.min(62));
    let num_layers = max_layers_minus1 + 1;

    // Step 1: profile_tier_level(0, vps_max_sub_layers_minus1) when multi-layer + internal base.
    if vps_max_layers_minus1 > 0 && base_layer_internal_flag {
        profile_tier_level(r, false, max_sub_layers_minus1)?;
    }

    // Steps 2-6: splitting_flag, scalability mask, layer_id_in_nuh, dimension_id.
    let splitting_flag = r.flag()?;
    let mut scalability_mask_flag = [false; 16];
    let mut sm_indices = Vec::new();
    for (idx, flag) in scalability_mask_flag.iter_mut().enumerate() {
        *flag = r.flag()?;
        if *flag {
            sm_indices.push(idx);
        }
    }
    let num_scalability_types = sm_indices.len();
    let len_entries = num_scalability_types.saturating_sub(usize::from(splitting_flag));
    let mut dim_id_len = vec![0u32; num_scalability_types];
    for len in dim_id_len.iter_mut().take(len_entries) {
        *len = r.bits(3)? + 1;
    }
    if splitting_flag && num_scalability_types > 0 {
        let used: u32 = dim_id_len.iter().take(len_entries).sum();
        if used >= 6 {
            return Err(Error::Invalid("VPS dimension_id lengths exceed 6 bits"));
        }
        dim_id_len[num_scalability_types - 1] = 6 - used;
    }
    let vps_nuh_layer_id_present_flag = r.flag()?;
    let mut layer_ids = vec![0u8; num_layers];
    let mut dim_ids = vec![vec![0u8; num_scalability_types]; num_layers];
    let mut dim_bit_offset = vec![0u32; num_scalability_types + 1];
    if splitting_flag {
        for j in 0..num_scalability_types {
            dim_bit_offset[j + 1] = dim_bit_offset[j] + dim_id_len[j];
        }
    }
    for i in 1..=max_layers_minus1 {
        let layer_id = if vps_nuh_layer_id_present_flag {
            r.bits(6)? as u8
        } else {
            i as u8
        };
        layer_ids[i] = layer_id;
        if !splitting_flag {
            for (j, &bits) in dim_id_len.iter().enumerate() {
                dim_ids[i][j] = r.bits(bits)? as u8;
            }
        } else {
            for j in 0..num_scalability_types {
                let lo = dim_bit_offset[j];
                let hi = dim_bit_offset[j + 1];
                let mask = (1u32 << hi) - 1;
                dim_ids[i][j] = ((u32::from(layer_id) & mask) >> lo) as u8;
            }
        }
    }

    // Derive ViewOrderIdx (scalability mask index 1 per Table F-1).
    let dimension = |mask_idx: usize| -> Vec<u8> {
        let j = sm_indices.iter().position(|&sm| sm == mask_idx);
        dim_ids.iter().map(|ids| j.map_or(0, |j| ids[j])).collect()
    };
    let view_order_idx: Vec<u16> = dimension(1).into_iter().map(u16::from).collect();
    let depth_layers = dimension(0).into_iter().map(|flag| flag != 0).collect();
    let aux_ids = dimension(3);
    let mut distinct_views: Vec<u16> = Vec::new();
    for &vo in &view_order_idx {
        if !distinct_views.contains(&vo) {
            distinct_views.push(vo);
        }
    }
    let num_views = distinct_views.len();
    let max_view_order = distinct_views.iter().copied().max().unwrap_or(0) as usize;

    // Steps 7-8: view_id_len & view_id_val.
    let view_id_len = r.bits(4)?;
    let mut view_ids = vec![0u16; max_view_order + 1];
    if view_id_len > 0 {
        for i in 0..num_views {
            let v = r.bits(view_id_len)? as u16;
            if let Some(slot) = view_ids.get_mut(i) {
                *slot = v;
            }
        }
    } else {
        for i in 0..num_layers {
            let vo = view_order_idx[i] as usize;
            if let Some(slot) = view_ids.get_mut(vo) {
                *slot = u16::from(layer_ids[i]);
            }
        }
    }

    // Step 9: direct_dependency_flag[i][j].
    let mut direct_dep = vec![vec![false; num_layers]; num_layers];
    let mut direct_ref_layers = vec![Vec::new(); num_layers];
    for i in 1..=max_layers_minus1 {
        for j in 0..i {
            if r.flag()? {
                direct_dep[i][j] = true;
                direct_ref_layers[i].push(layer_ids[j]);
            }
        }
    }

    // Derive layer dependency closure and tree partitions for step 10 (§F.7.4.3.1.1).
    let mut dep = direct_dep.clone();
    for i in 0..num_layers {
        for j in 0..i {
            if dep[i][j] {
                for k in 0..j {
                    if dep[j][k] {
                        dep[i][k] = true;
                    }
                }
            }
        }
    }
    let mut independent_layers = Vec::new();
    for (i, refs) in direct_ref_layers.iter().enumerate().take(num_layers) {
        if refs.is_empty() {
            independent_layers.push(i);
        }
    }
    let num_independent_layers = independent_layers.len();
    // TreePartitionLayerIdList, as layer indices.
    let mut tree_partitions: Vec<Vec<usize>> = vec![Vec::new(); num_independent_layers];
    if num_independent_layers > 0 {
        let mut assigned = vec![false; num_layers];
        for (p, &root) in independent_layers.iter().enumerate() {
            for (i, is_assigned) in assigned.iter_mut().enumerate().take(num_layers) {
                if !*is_assigned && (i == root || dep[i][root]) {
                    *is_assigned = true;
                    tree_partitions[p].push(i);
                }
            }
        }
    }

    // Build num_layers_in_id_list for base layer sets (0..=vps_num_layer_sets_minus1).
    let base_layer_sets = vps_num_layer_sets_minus1 + 1;
    let mut layer_set_layers: Vec<Vec<usize>> = Vec::with_capacity(base_layer_sets);
    layer_set_layers.push(vec![0]);
    for included in layer_id_included {
        let mut set = Vec::new();
        for (lidx, &lid) in layer_ids.iter().enumerate() {
            if included.get(usize::from(lid)).copied().unwrap_or(false) {
                set.push(lidx);
            }
        }
        layer_set_layers.push(set);
    }

    // Step 10: additional layer sets.
    let num_add_layer_sets = if num_independent_layers > 1 {
        let n = r.ue_max(1023, "num_add_layer_sets")? as usize;
        for _ in 0..n {
            let mut set = Vec::new();
            for tree in tree_partitions.iter().skip(1) {
                // highest_layer_idx_plus1
                let layers = r.bits(ceil_log2(tree.len() + 1))? as usize;
                set.extend(tree.iter().take(layers));
            }
            layer_set_layers.push(set);
        }
        n
    } else {
        0
    };
    let total_num_ls = base_layer_sets + num_add_layer_sets;

    // Step 11: vps_sub_layers_max_minus1_present_flag.
    let mut sub_layers_max_minus1 = vec![max_sub_layers_minus1 as u8; num_layers];
    if r.flag()? {
        for slot in &mut sub_layers_max_minus1 {
            *slot = r.bits(3)? as u8;
        }
    }

    // Step 12: max_tid_ref_present_flag.
    if r.flag()? {
        for i in 0..max_layers_minus1 {
            for dep_row in direct_dep.iter().take(max_layers_minus1 + 1).skip(i + 1) {
                if dep_row[i] {
                    r.bits(3)?; // max_tid_il_ref_pics_plus1[i][j]
                }
            }
        }
    }

    // Step 13: default_ref_layers_active_flag.
    let default_ref_layers_active_flag = r.flag()?;

    // Step 14: extra profile_tier_level entries.
    let vps_num_ptl_minus1 = r.ue_max(63, "vps_num_profile_tier_level_minus1")? as usize;
    let first_ptl = if base_layer_internal_flag { 2 } else { 1 };
    for _ in first_ptl..=vps_num_ptl_minus1 {
        let p_present = r.flag()?;
        profile_tier_level(r, p_present, max_sub_layers_minus1)?;
    }

    // Step 15: output layer sets.
    let (num_add_olss, default_output_layer_idc) = if total_num_ls > 1 {
        (r.ue_max(1023, "num_add_olss")? as usize, r.bits(2)? as u8)
    } else {
        (0, 0)
    };
    let num_olss = num_add_olss + total_num_ls;
    let ptl_idx_bits = if vps_num_ptl_minus1 > 0 {
        ceil_log2(vps_num_ptl_minus1 + 1)
    } else {
        0
    };
    let ls_idx_bits = if total_num_ls > 2 {
        ceil_log2(total_num_ls - 1)
    } else {
        0
    };
    for i in 1..num_olss {
        let ls_idx = if total_num_ls > 2 && i >= total_num_ls {
            r.bits(ls_idx_bits)? as usize + 1
        } else if i < total_num_ls {
            i
        } else {
            1
        };
        let ls = layer_set_layers
            .get(ls_idx)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let n_in_ls = ls.len();
        let mut output_layer_flag = vec![false; n_in_ls];
        if i > vps_num_layer_sets_minus1 || default_output_layer_idc == 2 {
            for flag in &mut output_layer_flag {
                *flag = r.flag()?;
            }
        } else if default_output_layer_idc == 0 {
            output_layer_flag.fill(true);
        } else if default_output_layer_idc == 1 && n_in_ls > 0 {
            output_layer_flag[n_in_ls - 1] = true;
        }
        let mut necessary = output_layer_flag.clone();
        for j in (0..n_in_ls).rev() {
            if necessary[j] {
                let curr_layer = ls[j];
                for k in 0..j {
                    if dep[curr_layer][ls[k]] {
                        necessary[k] = true;
                    }
                }
            }
        }
        if vps_num_ptl_minus1 > 0 {
            for &nec in &necessary {
                if nec {
                    r.bits(ptl_idx_bits)?;
                }
            }
        }
        let num_out = output_layer_flag.iter().filter(|&&f| f).count();
        if num_out == 1
            && let Some(pos) = output_layer_flag.iter().position(|&f| f)
            && !direct_ref_layers[ls[pos]].is_empty()
        {
            r.flag()?; // alt_output_layer_flag[i]
        }
    }

    // Step 16: rep_format() list.
    let vps_num_rep_formats_minus1 = r.ue_max(255, "vps_num_rep_formats_minus1")? as usize;
    let mut rep_formats = Vec::with_capacity(vps_num_rep_formats_minus1 + 1);
    for i in 0..=vps_num_rep_formats_minus1 {
        let rf = parse_rep_format(r, rep_formats.last())?;
        let _ = i;
        rep_formats.push(rf);
    }

    // Step 17: vps_rep_format_idx.
    let rep_format_idx_present_flag = vps_num_rep_formats_minus1 > 0 && r.flag()?;
    let mut layer_rep_format_idx = vec![0usize; num_layers];
    if rep_format_idx_present_flag {
        let bits = ceil_log2(vps_num_rep_formats_minus1 + 1);
        let start = usize::from(base_layer_internal_flag);
        for slot in layer_rep_format_idx.iter_mut().skip(start) {
            let idx = r.bits(bits)? as usize;
            if idx >= rep_formats.len() {
                return Err(Error::Invalid("vps_rep_format_idx out of range"));
            }
            *slot = idx;
        }
    }

    // Steps 18-20: active ref layer cap, POC LSB alignment, poc_lsb_not_present_flag.
    let max_one_active_ref_layer_flag = r.flag()?;
    let vps_poc_lsb_aligned_flag = r.flag()?;
    let mut poc_lsb_not_present = vec![false; num_layers];
    for i in 1..=max_layers_minus1 {
        if direct_ref_layers[i].is_empty() {
            poc_lsb_not_present[i] = r.flag()?;
        }
    }

    Ok(VpsExtension {
        layer_ids,
        view_order_idx,
        view_ids,
        direct_ref_layers,
        default_ref_layers_active_flag,
        max_one_active_ref_layer_flag,
        vps_poc_lsb_aligned_flag,
        poc_lsb_not_present,
        rep_formats,
        layer_rep_format_idx,
        sub_layers_max_minus1,
        aux_ids,
        depth_layers,
    })
}

/// Video parameter set (§7.3.2.1), including optional timing, HRD and multi-layer extension.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Vps {
    /// `vps_video_parameter_set_id`.
    pub vps_video_parameter_set_id: u8,
    /// `vps_max_layers_minus1 + 1`.
    pub max_layers: u8,
    /// `vps_max_sub_layers_minus1`.
    pub vps_max_sub_layers_minus1: u8,
    /// Profile, tier and level.
    pub profile_tier_level: ProfileTierLevel,
    /// `vps_max_dec_pic_buffering_minus1 + 1` of the highest sub-layer.
    pub max_dec_pic_buffering: u32,
    /// `vps_max_num_reorder_pics` of the highest sub-layer.
    pub max_num_reorder_pics: u32,
    /// `vps_max_latency_increase_plus1` of the highest sub-layer.
    pub max_latency_increase_plus1: u32,
    /// Timing information, if `vps_timing_info_present_flag` is set.
    pub timing_info: Option<TimingInfo>,
    /// First HRD parameter set from the VPS, if present.
    pub hrd: Option<HrdParameters>,
    /// Multi-layer extension (`vps_extension()`), if `vps_extension_flag` is set.
    pub extension: Option<VpsExtension>,
}

impl Vps {
    /// Parses a VPS RBSP.
    pub fn parse(rbsp: &[u8]) -> Result<Self, Error> {
        let mut r = BitReader::new(rbsp);
        let vps_video_parameter_set_id = r.bits(4)? as u8;
        let base_layer_internal_flag = r.flag()?;
        let _base_layer_available_flag = r.flag()?;
        let vps_max_layers_minus1 = r.bits(6)? as u8;
        let max_sub_layers_minus1 = r.bits(3)?;
        if max_sub_layers_minus1 > 6 {
            return Err(Error::Invalid("vps_max_sub_layers_minus1 > 6"));
        }
        r.flag()?; // vps_temporal_id_nesting_flag
        if r.bits(16)? != 0xFFFF {
            return Err(Error::Invalid("vps_reserved_0xffff_16bits"));
        }
        let profile_tier_level = profile_tier_level(&mut r, true, max_sub_layers_minus1)?;
        let sub_layer_ordering_present = r.flag()?;
        let first = if sub_layer_ordering_present {
            0
        } else {
            max_sub_layers_minus1
        };
        let (mut max_dec_pic_buffering, mut max_num_reorder_pics, mut max_latency_increase_plus1) =
            (1, 0, 0);
        for _ in first..=max_sub_layers_minus1 {
            max_dec_pic_buffering = r.ue_max(15, "vps_max_dec_pic_buffering_minus1")? + 1;
            max_num_reorder_pics = r.ue_max(16, "vps_max_num_reorder_pics")?;
            max_latency_increase_plus1 = r.ue()?;
        }
        let vps_max_layer_id = r.bits(6)? as usize;
        let vps_num_layer_sets_minus1 = r.ue_max(1023, "vps_num_layer_sets_minus1")? as usize;
        let mut layer_id_included = Vec::with_capacity(vps_num_layer_sets_minus1);
        for _ in 1..=vps_num_layer_sets_minus1 {
            let mut flags = vec![false; vps_max_layer_id + 1];
            for f in &mut flags {
                *f = r.flag()?;
            }
            layer_id_included.push(flags);
        }
        let mut timing_info = None;
        let mut hrd = None;
        if r.flag()? {
            // vps_timing_info_present_flag
            let num_units_in_tick = r.bits(32)?;
            let time_scale = r.bits(32)?;
            let num_ticks_poc_diff_one_minus1 = if r.flag()? { Some(r.ue()?) } else { None };
            timing_info = Some(TimingInfo {
                num_units_in_tick,
                time_scale,
                num_ticks_poc_diff_one_minus1,
            });
            let num_hrd = r.ue_max(1024, "vps_num_hrd_parameters")? as usize;
            for i in 0..num_hrd {
                r.ue_max(vps_num_layer_sets_minus1 as u32, "hrd_layer_set_idx")?;
                let cprms_present = if i > 0 { r.flag()? } else { true };
                let parsed = parse_hrd_parameters(&mut r, cprms_present, max_sub_layers_minus1)?;
                if hrd.is_none() {
                    hrd = Some(parsed);
                }
            }
        }
        let mut extension = None;
        if r.flag()? {
            // vps_extension_flag: alignment 1-bits up to a byte boundary (§7.3.2.1).
            while !r.is_byte_aligned() {
                r.flag()?;
            }
            extension = Some(parse_vps_extension(
                &mut r,
                base_layer_internal_flag,
                vps_max_layers_minus1,
                max_sub_layers_minus1,
                vps_num_layer_sets_minus1,
                &layer_id_included,
            )?);
        }
        Ok(Self {
            vps_video_parameter_set_id,
            max_layers: vps_max_layers_minus1 + 1,
            vps_max_sub_layers_minus1: max_sub_layers_minus1 as u8,
            profile_tier_level,
            max_dec_pic_buffering,
            max_num_reorder_pics,
            max_latency_increase_plus1,
            timing_info,
            hrd,
            extension,
        })
    }
}

/// Scaling matrices (`scaling_list_data()`, §7.3.4), indexed `[sizeId][matrixId]`.
///
/// `sizeId` 0..=3 is 4×4, 8×8, 16×16, 32×32; `matrixId` 0..=2 are intra Y/Cb/Cr, 3..=5 inter.
/// Coefficients are stored in coded order (up-right diagonal scan), as in the spec's
/// `ScalingList[sizeId][matrixId][i]`; the decoder maps them to positions later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalingList {
    /// `ScalingList[sizeId][matrixId][i]`, 16 coefficients for sizeId 0, 64 otherwise.
    pub lists: [[Vec<u8>; 6]; 4],
    /// `scaling_list_dc_coef_minus8 + 8` for sizeId 2 and 3 (16×16 and 32×32).
    pub dc: [[u8; 6]; 2],
}

/// Default 8×8 intra scaling list (Table 7-6), in up-right diagonal order.
#[rustfmt::skip]
const DEFAULT_INTRA_8X8: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18,
    17, 18, 18, 17, 18, 21, 19, 20, 21, 20, 19, 21, 24, 22, 22, 24,
    24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29, 31, 35, 35, 31,
    29, 36, 41, 44, 41, 36, 47, 54, 54, 47, 65, 70, 65, 88, 88, 115,
];

/// Default 8×8 inter scaling list (Table 7-6), in up-right diagonal order.
#[rustfmt::skip]
const DEFAULT_INTER_8X8: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18,
    18, 18, 18, 18, 18, 20, 20, 20, 20, 20, 20, 20, 24, 24, 24, 24,
    24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28, 28, 28, 28, 28,
    28, 33, 33, 33, 33, 33, 41, 41, 41, 41, 54, 54, 54, 71, 71, 91,
];

impl ScalingList {
    /// Default lists (Table 7-5 and 7-6), used when scaling lists are enabled but not transmitted.
    pub fn default_lists() -> Self {
        let lists = core::array::from_fn(|size_id| {
            core::array::from_fn(|matrix_id| Self::default_list(size_id, matrix_id))
        });
        Self {
            lists,
            dc: [[16; 6]; 2],
        }
    }

    fn default_list(size_id: usize, matrix_id: usize) -> Vec<u8> {
        match (size_id, matrix_id) {
            (0, _) => vec![16; 16],
            (_, 0..=2) => DEFAULT_INTRA_8X8.to_vec(),
            _ => DEFAULT_INTER_8X8.to_vec(),
        }
    }

    fn parse(r: &mut BitReader<'_>) -> Result<Self, Error> {
        let mut s = Self::default_lists();
        for size_id in 0..4 {
            let step = if size_id == 3 { 3 } else { 1 };
            for matrix_id in (0..6).step_by(step) {
                let pred_mode_flag = r.flag()?;
                if !pred_mode_flag {
                    let delta = r.ue_max(
                        matrix_id as u32 / step as u32,
                        "scaling_list_pred_matrix_id_delta",
                    )? as usize;
                    if delta == 0 {
                        s.lists[size_id][matrix_id] = Self::default_list(size_id, matrix_id);
                        if size_id > 1 {
                            s.dc[size_id - 2][matrix_id] = 16;
                        }
                    } else {
                        let ref_id = matrix_id - delta * step;
                        s.lists[size_id][matrix_id] = s.lists[size_id][ref_id].clone();
                        if size_id > 1 {
                            s.dc[size_id - 2][matrix_id] = s.dc[size_id - 2][ref_id];
                        }
                    }
                } else {
                    let coef_num = if size_id == 0 { 16 } else { 64 };
                    let mut next_coef: i32 = 8;
                    if size_id > 1 {
                        let dc = r.se_range(-7, 247, "scaling_list_dc_coef_minus8")? + 8;
                        next_coef = dc;
                        s.dc[size_id - 2][matrix_id] = dc as u8;
                    }
                    let list = &mut s.lists[size_id][matrix_id];
                    list.clear();
                    for _ in 0..coef_num {
                        let delta = r.se_range(-128, 127, "scaling_list_delta_coef")?;
                        next_coef = (next_coef + delta + 256) % 256;
                        if next_coef == 0 {
                            return Err(Error::Invalid("scaling list coefficient is 0"));
                        }
                        list.push(next_coef as u8);
                    }
                }
            }
            if size_id == 3 {
                // Chroma 32×32 lists (only used with 4:4:4) are copied from the 16×16 ones (§7.4.5).
                for matrix_id in [1, 2, 4, 5] {
                    s.lists[3][matrix_id] = s.lists[2][matrix_id].clone();
                    s.dc[1][matrix_id] = s.dc[0][matrix_id];
                }
            }
        }
        Ok(s)
    }
}

/// One picture of a short-term reference picture set (§7.4.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortTermRefPic {
    /// `DeltaPocS0` / `DeltaPocS1`: POC difference with the current picture, negative for a
    /// picture that precedes it and positive for one that follows it in output order.
    pub delta_poc: i32,
    /// `UsedByCurrPicS0` / `UsedByCurrPicS1`: whether the current picture may reference it.
    pub used_by_curr_pic: bool,
}

/// A short-term reference picture set (§7.3.7), in the order the spec derives it: negative
/// delta POCs from the nearest to the farthest, then positive ones from the nearest to the
/// farthest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortTermRps {
    /// Pictures that precede the current one (negative delta POC).
    pub negative: Vec<ShortTermRefPic>,
    /// Pictures that follow the current one (positive delta POC).
    pub positive: Vec<ShortTermRefPic>,
}

impl ShortTermRps {
    /// `NumDeltaPocs`.
    pub fn num_delta_pocs(&self) -> u32 {
        (self.negative.len() + self.positive.len()) as u32
    }

    /// `NumPicTotalCurr` contributed by this set: the number of pictures used by the current
    /// picture.
    pub fn used_count(&self) -> usize {
        self.negative
            .iter()
            .chain(&self.positive)
            .filter(|p| p.used_by_curr_pic)
            .count()
    }
}

/// Reads one `st_ref_pic_set(stRpsIdx)` (§7.3.7).
///
/// `rps` holds the sets decoded so far. In a slice header (`in_slice_header`),
/// `delta_idx_minus1` selects the reference set; in the SPS it is always the previous set.
pub(crate) fn parse_st_ref_pic_set(
    r: &mut BitReader<'_>,
    idx: usize,
    rps: &[ShortTermRps],
    in_slice_header: bool,
) -> Result<ShortTermRps, Error> {
    let inter_ref_pic_set_prediction_flag = idx != 0 && r.flag()?;
    if inter_ref_pic_set_prediction_flag {
        let delta_idx = if in_slice_header {
            r.ue_max(idx as u32 - 1, "delta_idx_minus1")? as usize + 1
        } else {
            1
        };
        let ref_set = rps
            .get(idx.checked_sub(delta_idx).ok_or(Error::Invalid(
                "st_ref_pic_set: reference set index out of range",
            ))?)
            .ok_or(Error::Invalid(
                "st_ref_pic_set: reference set is not decoded yet",
            ))?;
        let delta_rps_sign = r.flag()?;
        let abs_delta_rps_minus1 = r.ue_max(32767, "abs_delta_rps_minus1")? as i32;
        let delta_rps = (1 - 2 * i32::from(delta_rps_sign)) * (abs_delta_rps_minus1 + 1);

        let ref_len = ref_set.negative.len() + ref_set.positive.len();
        let mut used = Vec::with_capacity(ref_len + 1);
        let mut use_delta = Vec::with_capacity(ref_len + 1);
        for _ in 0..=ref_len {
            let used_by_curr_pic_flag = r.flag()?;
            let use_delta_flag = if used_by_curr_pic_flag {
                true
            } else {
                r.flag()?
            };
            used.push(used_by_curr_pic_flag);
            use_delta.push(use_delta_flag);
        }

        let mut set = ShortTermRps::default();
        for (j, (&used, &use_delta)) in used.iter().zip(&use_delta).enumerate() {
            if !use_delta {
                continue;
            }
            let base = if j < ref_len {
                if j < ref_set.negative.len() {
                    ref_set.negative[j].delta_poc
                } else {
                    ref_set.positive[j - ref_set.negative.len()].delta_poc
                }
            } else {
                0
            };
            let delta_poc = base + delta_rps;
            let pic = ShortTermRefPic {
                delta_poc,
                used_by_curr_pic: used,
            };
            if delta_poc < 0 {
                set.negative.push(pic);
            } else if delta_poc > 0 {
                set.positive.push(pic);
            }
        }
        // §7.4.8: negative pictures in decreasing order (nearest first), positive ones in
        // increasing order (nearest first).
        set.negative.sort_by_key(|p| -p.delta_poc);
        set.positive.sort_by_key(|p| p.delta_poc);
        Ok(set)
    } else {
        let num_negative_pics = r.ue_max(16, "num_negative_pics")?;
        let num_positive_pics = r.ue_max(16, "num_positive_pics")?;
        let mut set = ShortTermRps::default();
        let mut delta_poc = 0;
        for _ in 0..num_negative_pics {
            delta_poc -= r.ue_max(32767, "delta_poc_s0_minus1")? as i32 + 1;
            let used_by_curr_pic = r.flag()?;
            set.negative.push(ShortTermRefPic {
                delta_poc,
                used_by_curr_pic,
            });
        }
        delta_poc = 0;
        for _ in 0..num_positive_pics {
            delta_poc += r.ue_max(32767, "delta_poc_s1_minus1")? as i32 + 1;
            let used_by_curr_pic = r.flag()?;
            set.positive.push(ShortTermRefPic {
                delta_poc,
                used_by_curr_pic,
            });
        }
        Ok(set)
    }
}

fn skip_sub_layer_hrd(r: &mut BitReader<'_>, cpb_cnt: u32, sub_pic: bool) -> Result<(), Error> {
    for _ in 0..cpb_cnt {
        r.ue()?; // bit_rate_value_minus1
        r.ue()?; // cpb_size_value_minus1
        if sub_pic {
            r.ue()?; // cpb_size_du_value_minus1
            r.ue()?; // bit_rate_du_value_minus1
        }
        r.flag()?; // cbr_flag
    }
    Ok(())
}

/// Timing information from VUI (§E.2.1) or VPS (§7.3.2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TimingInfo {
    /// `num_units_in_tick` / `vps_num_units_in_tick`.
    pub num_units_in_tick: u32,
    /// `time_scale` / `vps_time_scale`.
    pub time_scale: u32,
    /// `num_ticks_poc_diff_one_minus1`, when `poc_proportional_to_timing_flag` is set.
    pub num_ticks_poc_diff_one_minus1: Option<u32>,
}

impl TimingInfo {
    /// Nominal frame rate as `(numerator, denominator)` (`time_scale / num_units_in_tick`),
    /// or `None` when either field is zero.
    pub fn frame_rate(&self) -> Option<(u32, u32)> {
        (self.time_scale > 0 && self.num_units_in_tick > 0)
            .then_some((self.time_scale, self.num_units_in_tick))
    }
}

/// Per-sub-layer HRD flags (§E.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubLayerHrd {
    /// `fixed_pic_rate_general_flag`.
    pub fixed_pic_rate_general_flag: bool,
    /// `fixed_pic_rate_within_cvs_flag`.
    pub fixed_pic_rate_within_cvs_flag: bool,
    /// `elemental_duration_in_tc_minus1`, when `fixed_pic_rate_within_cvs_flag` is set.
    pub elemental_duration_in_tc_minus1: Option<u32>,
    /// `low_delay_hrd_flag`.
    pub low_delay_hrd_flag: bool,
    /// `cpb_cnt_minus1`.
    pub cpb_cnt_minus1: u8,
}

/// Hypothetical reference decoder parameters (`hrd_parameters()`, §E.2.2).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HrdParameters {
    /// `nal_hrd_parameters_present_flag`.
    pub nal_hrd_parameters_present_flag: bool,
    /// `vcl_hrd_parameters_present_flag`.
    pub vcl_hrd_parameters_present_flag: bool,
    /// `sub_pic_hrd_params_present_flag`.
    pub sub_pic_hrd_params_present_flag: bool,
    /// `initial_cpb_removal_delay_length_minus1` (default 23 per §E.3.2).
    pub initial_cpb_removal_delay_length_minus1: u8,
    /// `au_cpb_removal_delay_length_minus1` (default 23 per §E.3.2).
    pub au_cpb_removal_delay_length_minus1: u8,
    /// `dpb_output_delay_length_minus1` (default 23 per §E.3.2).
    pub dpb_output_delay_length_minus1: u8,
    /// Flags for each temporal sub-layer `0..=max_sub_layers_minus1`.
    pub sub_layers: Vec<SubLayerHrd>,
}

/// Parses `hrd_parameters(commonInfPresentFlag, maxNumSubLayersMinus1)` (§E.2.2).
fn parse_hrd_parameters(
    r: &mut BitReader<'_>,
    common: bool,
    max_sub_layers_minus1: u32,
) -> Result<HrdParameters, Error> {
    let (mut nal, mut vcl, mut sub_pic) = (false, false, false);
    let (mut init_len, mut au_len, mut dpb_len) = (23u8, 23u8, 23u8);
    if common {
        nal = r.flag()?;
        vcl = r.flag()?;
        if nal || vcl {
            sub_pic = r.flag()?;
            if sub_pic {
                r.skip(8 + 5 + 1 + 5)?;
            }
            r.skip(4 + 4)?; // bit_rate_scale, cpb_size_scale
            if sub_pic {
                r.skip(4)?; // cpb_size_du_scale
            }
            init_len = r.bits(5)? as u8;
            au_len = r.bits(5)? as u8;
            dpb_len = r.bits(5)? as u8;
        }
    }
    let mut sub_layers = Vec::with_capacity(max_sub_layers_minus1 as usize + 1);
    for _ in 0..=max_sub_layers_minus1 {
        let fixed_pic_rate_general_flag = r.flag()?;
        let fixed_pic_rate_within_cvs_flag = fixed_pic_rate_general_flag || r.flag()?;
        let mut elemental_duration_in_tc_minus1 = None;
        let mut low_delay_hrd_flag = false;
        if fixed_pic_rate_within_cvs_flag {
            elemental_duration_in_tc_minus1 = Some(r.ue()?);
        } else {
            low_delay_hrd_flag = r.flag()?;
        }
        let mut cpb_cnt_minus1 = 0u32;
        if !low_delay_hrd_flag {
            cpb_cnt_minus1 = r.ue_max(31, "cpb_cnt_minus1")?;
        }
        let cpb_cnt = cpb_cnt_minus1 + 1;
        if nal {
            skip_sub_layer_hrd(r, cpb_cnt, sub_pic)?;
        }
        if vcl {
            skip_sub_layer_hrd(r, cpb_cnt, sub_pic)?;
        }
        sub_layers.push(SubLayerHrd {
            fixed_pic_rate_general_flag,
            fixed_pic_rate_within_cvs_flag,
            elemental_duration_in_tc_minus1,
            low_delay_hrd_flag,
            cpb_cnt_minus1: cpb_cnt_minus1 as u8,
        });
    }
    Ok(HrdParameters {
        nal_hrd_parameters_present_flag: nal,
        vcl_hrd_parameters_present_flag: vcl,
        sub_pic_hrd_params_present_flag: sub_pic,
        initial_cpb_removal_delay_length_minus1: init_len,
        au_cpb_removal_delay_length_minus1: au_len,
        dpb_output_delay_length_minus1: dpb_len,
        sub_layers,
    })
}

/// Video usability information (§E.2.1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Vui {
    /// `video_full_range_flag`.
    pub video_full_range_flag: bool,
    /// `colour_primaries` (2 = unspecified).
    pub colour_primaries: u8,
    /// `transfer_characteristics` (2 = unspecified).
    pub transfer_characteristics: u8,
    /// `matrix_coeffs` (2 = unspecified).
    pub matrix_coeffs: u8,
    /// `neutral_chroma_indication_flag`.
    pub neutral_chroma_indication_flag: bool,
    /// `field_seq_flag`.
    pub field_seq_flag: bool,
    /// `frame_field_info_present_flag`.
    pub frame_field_info_present_flag: bool,
    /// Timing information, if `vui_timing_info_present_flag` is set.
    pub timing_info: Option<TimingInfo>,
    /// HRD parameters, if `vui_hrd_parameters_present_flag` is set.
    pub hrd: Option<HrdParameters>,
}

fn parse_vui(r: &mut BitReader<'_>, max_sub_layers_minus1: u32) -> Result<Vui, Error> {
    let mut vui = Vui {
        colour_primaries: 2,
        transfer_characteristics: 2,
        matrix_coeffs: 2,
        ..Vui::default()
    };
    if r.flag()? {
        // aspect_ratio_info_present_flag
        if r.bits(8)? == 255 {
            r.skip(32)?; // sar_width, sar_height
        }
    }
    if r.flag()? {
        r.flag()?; // overscan_appropriate_flag
    }
    if r.flag()? {
        // video_signal_type_present_flag
        r.bits(3)?; // video_format
        vui.video_full_range_flag = r.flag()?;
        if r.flag()? {
            vui.colour_primaries = r.bits(8)? as u8;
            vui.transfer_characteristics = r.bits(8)? as u8;
            vui.matrix_coeffs = r.bits(8)? as u8;
        }
    }
    if r.flag()? {
        r.ue()?; // chroma_sample_loc_type_top_field
        r.ue()?; // chroma_sample_loc_type_bottom_field
    }
    vui.neutral_chroma_indication_flag = r.flag()?;
    vui.field_seq_flag = r.flag()?;
    vui.frame_field_info_present_flag = r.flag()?;
    if r.flag()? {
        // default_display_window_flag
        for _ in 0..4 {
            r.ue()?;
        }
    }
    if r.flag()? {
        // vui_timing_info_present_flag
        let num_units_in_tick = r.bits(32)?;
        let time_scale = r.bits(32)?;
        let num_ticks_poc_diff_one_minus1 = if r.flag()? { Some(r.ue()?) } else { None };
        vui.timing_info = Some(TimingInfo {
            num_units_in_tick,
            time_scale,
            num_ticks_poc_diff_one_minus1,
        });
        if r.flag()? {
            vui.hrd = Some(parse_hrd_parameters(r, true, max_sub_layers_minus1)?);
        }
    }
    if r.flag()? {
        // bitstream_restriction_flag
        r.skip(3)?;
        for _ in 0..5 {
            r.ue()?;
        }
    }
    Ok(vui)
}

/// `sps_range_extension()` (§7.3.2.2.2), used by Range Extensions profiles (4:4:4, high bit depths).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SpsRangeExtension {
    /// `transform_skip_rotation_enabled_flag`.
    pub transform_skip_rotation_enabled_flag: bool,
    /// `transform_skip_context_enabled_flag`.
    pub transform_skip_context_enabled_flag: bool,
    /// `implicit_rdpcm_enabled_flag`.
    pub implicit_rdpcm_enabled_flag: bool,
    /// `explicit_rdpcm_enabled_flag`.
    pub explicit_rdpcm_enabled_flag: bool,
    /// `extended_precision_processing_flag`.
    pub extended_precision_processing_flag: bool,
    /// `intra_smoothing_disabled_flag`.
    pub intra_smoothing_disabled_flag: bool,
    /// `high_precision_offsets_enabled_flag`.
    pub high_precision_offsets_enabled_flag: bool,
    /// `persistent_rice_adaptation_enabled_flag`.
    pub persistent_rice_adaptation_enabled_flag: bool,
    /// `cabac_bypass_alignment_enabled_flag`.
    pub cabac_bypass_alignment_enabled_flag: bool,
}

/// PCM parameters, present when `pcm_enabled_flag` is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pcm {
    /// `pcm_sample_bit_depth_luma_minus1 + 1`.
    pub bit_depth_luma: u8,
    /// `pcm_sample_bit_depth_chroma_minus1 + 1`.
    pub bit_depth_chroma: u8,
    /// `Log2MinIpcmCbSizeY`.
    pub log2_min_size: u8,
    /// `Log2MaxIpcmCbSizeY`.
    pub log2_max_size: u8,
    /// `pcm_loop_filter_disabled_flag`.
    pub loop_filter_disabled_flag: bool,
}

/// Sequence parameter set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    /// `sps_video_parameter_set_id`.
    pub sps_video_parameter_set_id: u8,
    /// `sps_max_sub_layers_minus1`.
    pub sps_max_sub_layers_minus1: u8,
    /// Profile, tier and level.
    pub profile_tier_level: ProfileTierLevel,
    /// `sps_seq_parameter_set_id` (0..=15).
    pub sps_seq_parameter_set_id: u8,
    /// `chroma_format_idc`: 0 = monochrome, 1 = 4:2:0, 2 = 4:2:2, 3 = 4:4:4.
    pub chroma_format_idc: u8,
    /// `separate_colour_plane_flag`.
    pub separate_colour_plane_flag: bool,
    /// `pic_width_in_luma_samples` (coded width, before cropping).
    pub pic_width_in_luma_samples: u32,
    /// `pic_height_in_luma_samples` (coded height, before cropping).
    pub pic_height_in_luma_samples: u32,
    /// Conformance window `[left, right, top, bottom]`, in chroma sample units.
    pub conf_win_offsets: [u32; 4],
    /// `BitDepthY`.
    pub bit_depth_luma: u8,
    /// `BitDepthC`.
    pub bit_depth_chroma: u8,
    /// `log2_max_pic_order_cnt_lsb_minus4 + 4`, needed to parse slice headers.
    pub log2_max_pic_order_cnt_lsb: u8,
    /// `sps_max_num_reorder_pics` of the highest sub-layer: how many pictures may precede
    /// a picture in decoding order and follow it in output order.
    pub max_num_reorder_pics: u32,
    /// `sps_max_dec_pic_buffering_minus1 + 1` of the highest sub-layer: the DPB size.
    pub max_dec_pic_buffering: u32,
    /// `sps_max_latency_increase_plus1` of the highest sub-layer (0: no latency limit).
    pub max_latency_increase_plus1: u32,
    /// `MinCbLog2SizeY`.
    pub log2_min_luma_coding_block_size: u8,
    /// `CtbLog2SizeY`.
    pub log2_ctb_size: u8,
    /// `MinTbLog2SizeY`.
    pub log2_min_luma_transform_block_size: u8,
    /// `MaxTbLog2SizeY`.
    pub log2_max_luma_transform_block_size: u8,
    /// `max_transform_hierarchy_depth_inter`.
    pub max_transform_hierarchy_depth_inter: u8,
    /// `max_transform_hierarchy_depth_intra`.
    pub max_transform_hierarchy_depth_intra: u8,
    /// Scaling lists in use, if `scaling_list_enabled_flag` is set.
    pub scaling_list: Option<ScalingList>,
    /// `amp_enabled_flag`.
    pub amp_enabled_flag: bool,
    /// `sample_adaptive_offset_enabled_flag`.
    pub sample_adaptive_offset_enabled_flag: bool,
    /// PCM parameters, if `pcm_enabled_flag` is set.
    pub pcm: Option<Pcm>,
    /// Short-term reference picture sets, one per `num_short_term_ref_pic_sets` entry.
    pub st_rps: Vec<ShortTermRps>,
    /// `NumDeltaPocs` of each short-term reference picture set; its length is
    /// `num_short_term_ref_pic_sets`. Kept alongside [`Sps::st_rps`] for callers that only
    /// need the counts.
    pub st_rps_num_delta_pocs: Vec<u32>,
    /// `long_term_ref_pics_present_flag`.
    pub long_term_ref_pics_present_flag: bool,
    /// `num_long_term_ref_pics_sps`, needed to parse slice headers.
    pub num_long_term_ref_pics_sps: u8,
    /// Long-term reference picture candidates of the SPS: `lt_ref_pic_poc_lsb_sps` and
    /// `used_by_curr_pic_lt_sps_flag`.
    pub lt_ref_pics_sps: Vec<(u32, bool)>,
    /// `sps_temporal_mvp_enabled_flag`.
    pub sps_temporal_mvp_enabled_flag: bool,
    /// `strong_intra_smoothing_enabled_flag`.
    pub strong_intra_smoothing_enabled_flag: bool,
    /// Video usability information, if present.
    pub vui: Option<Vui>,
    /// Range extension flags (all false when absent).
    pub range_extension: SpsRangeExtension,
    /// Tools for screen content, all off when absent.
    pub scc_extension: SpsSccExtension,
    /// `inter_view_mv_vert_constraint_flag` from `sps_multilayer_extension()` (§F.7.3.2.2.2).
    pub inter_view_mv_vert_constraint_flag: bool,
    /// `sps_3d_extension_flag`: the layers above the base one use the tools of 3D-HEVC, which are
    /// not implemented. The base layer does not.
    pub sps_3d_extension_flag: bool,
}

impl Sps {
    /// Parses an SPS RBSP for a base-layer (`layer_id == 0`) or self-contained SPS.
    pub fn parse(rbsp: &[u8]) -> Result<Self, Error> {
        let empty: [Option<Vps>; 16] = Default::default();
        Self::parse_with_vps(rbsp, 0, &empty)
    }

    /// Parses an SPS RBSP, resolving multi-layer inheritance (`MultiLayerExtSpsFlag`,
    /// §F.7.3.2.2.1) from `vps_list` when `layer_id != 0` and
    /// `sps_ext_or_max_sub_layers_minus1 == 7`.
    pub fn parse_with_vps(
        rbsp: &[u8],
        layer_id: u8,
        vps_list: &[Option<Vps>; 16],
    ) -> Result<Self, Error> {
        let mut r = BitReader::new(rbsp);
        let sps_video_parameter_set_id = r.bits(4)? as u8;
        let ext_or_max_sub_layers_minus1 = r.bits(3)?;
        let multi_layer_ext = layer_id != 0 && ext_or_max_sub_layers_minus1 == 7;
        let vps_ref = if multi_layer_ext {
            Some(
                vps_list[usize::from(sps_video_parameter_set_id)]
                    .as_ref()
                    .ok_or(Error::Invalid("multilayer SPS refers to a missing VPS"))?,
            )
        } else {
            None
        };
        let (max_sub_layers_minus1, profile_tier_level) = if let Some(vps) = vps_ref {
            let max_sl = u32::from(vps.vps_max_sub_layers_minus1);
            (max_sl, vps.profile_tier_level.clone())
        } else {
            if ext_or_max_sub_layers_minus1 > 6 {
                return Err(Error::Invalid("sps_max_sub_layers_minus1 > 6"));
            }
            r.flag()?; // sps_temporal_id_nesting_flag
            let ptl = profile_tier_level(&mut r, true, ext_or_max_sub_layers_minus1)?;
            (ext_or_max_sub_layers_minus1, ptl)
        };
        let sps_seq_parameter_set_id = r.ue_max(15, "sps_seq_parameter_set_id")? as u8;
        let (
            chroma_format_idc,
            separate_colour_plane_flag,
            pic_width_in_luma_samples,
            pic_height_in_luma_samples,
            conf_win_offsets,
            bit_depth_luma,
            bit_depth_chroma,
        ) = if let Some(vps) = vps_ref {
            let ext = vps
                .extension
                .as_ref()
                .ok_or(Error::Invalid("multilayer SPS requires vps_extension"))?;
            let rf = if r.flag()? {
                // update_rep_format_flag
                let idx = r.bits(8)? as usize;
                ext.rep_formats
                    .get(idx)
                    .ok_or(Error::Invalid("sps_rep_format_idx out of range"))?
            } else {
                ext.rep_format_for_layer(layer_id)
                    .or_else(|| ext.rep_formats.first())
                    .ok_or(Error::Invalid("VPS has no rep_format for layer"))?
            };
            if rf.pic_width_in_luma_samples > 65536 || rf.pic_height_in_luma_samples > 65536 {
                return Err(Error::Invalid("picture size above 65536"));
            }
            (
                rf.chroma_format_idc,
                rf.separate_colour_plane_flag,
                rf.pic_width_in_luma_samples,
                rf.pic_height_in_luma_samples,
                rf.conf_win_offsets,
                rf.bit_depth_luma,
                rf.bit_depth_chroma,
            )
        } else {
            let chroma_format_idc = r.ue_max(3, "chroma_format_idc")? as u8;
            let separate_colour_plane_flag = chroma_format_idc == 3 && r.flag()?;
            let pic_width_in_luma_samples = r.ue()?;
            let pic_height_in_luma_samples = r.ue()?;
            if pic_width_in_luma_samples == 0 || pic_height_in_luma_samples == 0 {
                return Err(Error::Invalid("picture size is 0"));
            }
            // Keeps PicSizeInCtbsY and tile counts within u32 before any size limit is checked.
            if pic_width_in_luma_samples > 65536 || pic_height_in_luma_samples > 65536 {
                return Err(Error::Invalid("picture size above 65536"));
            }
            let mut conf_win_offsets = [0; 4];
            if r.flag()? {
                for o in &mut conf_win_offsets {
                    *o = r.ue()?;
                }
            }
            let bit_depth_luma = r.ue_max(8, "bit_depth_luma_minus8")? as u8 + 8;
            let bit_depth_chroma = r.ue_max(8, "bit_depth_chroma_minus8")? as u8 + 8;
            (
                chroma_format_idc,
                separate_colour_plane_flag,
                pic_width_in_luma_samples,
                pic_height_in_luma_samples,
                conf_win_offsets,
                bit_depth_luma,
                bit_depth_chroma,
            )
        };
        // The three are decoded as luma: nothing tells what to do with the depth of the chroma.
        if separate_colour_plane_flag && bit_depth_luma != bit_depth_chroma {
            return Err(Error::Unimplemented("separate colour planes of two depths"));
        }
        if separate_colour_plane_flag && layer_id > 0 {
            return Err(Error::Unimplemented(
                "separate colour planes in other layers",
            ));
        }
        let log2_max_pic_order_cnt_lsb =
            r.ue_max(12, "log2_max_pic_order_cnt_lsb_minus4")? as u8 + 4;
        let (max_num_reorder_pics, max_dec_pic_buffering, max_latency_increase_plus1) =
            if let Some(vps) = vps_ref {
                (
                    vps.max_num_reorder_pics,
                    vps.max_dec_pic_buffering,
                    vps.max_latency_increase_plus1,
                )
            } else {
                let sub_layer_ordering_info_present_flag = r.flag()?;
                let first = if sub_layer_ordering_info_present_flag {
                    0
                } else {
                    max_sub_layers_minus1
                };
                let (mut reorder, mut buffering, mut latency) = (0, 1, 0);
                for _ in first..=max_sub_layers_minus1 {
                    buffering = r.ue_max(15, "sps_max_dec_pic_buffering_minus1")? + 1;
                    reorder = r.ue_max(16, "sps_max_num_reorder_pics")?;
                    latency = r.ue()?;
                }
                (reorder, buffering, latency)
            };
        let log2_min_cb = r.ue_max(3, "log2_min_luma_coding_block_size_minus3")? + 3;
        let log2_ctb = log2_min_cb + r.ue_max(3, "log2_diff_max_min_luma_coding_block_size")?;
        let log2_min_tb = r.ue_max(3, "log2_min_luma_transform_block_size_minus2")? + 2;
        let log2_max_tb =
            log2_min_tb + r.ue_max(3, "log2_diff_max_min_luma_transform_block_size")?;
        if !(4..=6).contains(&log2_ctb) {
            return Err(Error::Invalid("CTB size must be 16, 32 or 64"));
        }
        if log2_min_tb >= log2_min_cb || log2_max_tb > log2_ctb.min(5) {
            return Err(Error::Invalid("inconsistent transform block sizes"));
        }
        if pic_width_in_luma_samples % (1 << log2_min_cb) != 0
            || pic_height_in_luma_samples % (1 << log2_min_cb) != 0
        {
            return Err(Error::Invalid(
                "picture size is not a multiple of the minimum coding block size",
            ));
        }
        let depth_max = log2_ctb - log2_min_tb;
        let max_transform_hierarchy_depth_inter =
            r.ue_max(depth_max, "max_transform_hierarchy_depth_inter")? as u8;
        let max_transform_hierarchy_depth_intra =
            r.ue_max(depth_max, "max_transform_hierarchy_depth_intra")? as u8;

        let scaling_list = if r.flag()? {
            // sps_infer_scaling_list_flag
            if vps_ref.is_some() && r.flag()? {
                return Err(Error::Unimplemented("scaling lists of another layer"));
            }
            Some(if r.flag()? {
                ScalingList::parse(&mut r)?
            } else {
                ScalingList::default_lists()
            })
        } else {
            None
        };
        let amp_enabled_flag = r.flag()?;
        let sample_adaptive_offset_enabled_flag = r.flag()?;
        let pcm = if r.flag()? {
            let bit_depth_luma_pcm = r.bits(4)? as u8 + 1;
            let bit_depth_chroma_pcm = r.bits(4)? as u8 + 1;
            let log2_min_size =
                r.ue_max(2, "log2_min_pcm_luma_coding_block_size_minus3")? as u8 + 3;
            let log2_max_size =
                log2_min_size + r.ue_max(2, "log2_diff_max_min_pcm_luma_coding_block_size")? as u8;
            if bit_depth_luma_pcm > bit_depth_luma || bit_depth_chroma_pcm > bit_depth_chroma {
                return Err(Error::Invalid(
                    "PCM bit depth larger than picture bit depth",
                ));
            }
            Some(Pcm {
                bit_depth_luma: bit_depth_luma_pcm,
                bit_depth_chroma: bit_depth_chroma_pcm,
                log2_min_size,
                log2_max_size,
                loop_filter_disabled_flag: r.flag()?,
            })
        } else {
            None
        };

        let num_short_term_ref_pic_sets = r.ue_max(64, "num_short_term_ref_pic_sets")? as usize;
        let mut st_rps = Vec::with_capacity(num_short_term_ref_pic_sets);
        for i in 0..num_short_term_ref_pic_sets {
            st_rps.push(parse_st_ref_pic_set(&mut r, i, &st_rps, false)?);
        }
        let num_delta_pocs = st_rps.iter().map(ShortTermRps::num_delta_pocs).collect();
        let long_term_ref_pics_present_flag = r.flag()?;
        let mut num_long_term_ref_pics_sps = 0;
        let mut lt_ref_pics_sps = Vec::new();
        if long_term_ref_pics_present_flag {
            num_long_term_ref_pics_sps = r.ue_max(32, "num_long_term_ref_pics_sps")? as u8;
            for _ in 0..num_long_term_ref_pics_sps {
                let lsb = r.bits(u32::from(log2_max_pic_order_cnt_lsb))?;
                lt_ref_pics_sps.push((lsb, r.flag()?));
            }
        }
        let sps_temporal_mvp_enabled_flag = r.flag()?;
        let strong_intra_smoothing_enabled_flag = r.flag()?;
        let vui = if r.flag()? {
            Some(parse_vui(&mut r, max_sub_layers_minus1)?)
        } else {
            None
        };

        let mut range_extension = SpsRangeExtension::default();
        let mut scc_extension = SpsSccExtension::default();
        let mut inter_view_mv_vert_constraint_flag = false;
        let mut sps_3d_extension_flag = false;
        if r.flag()? {
            // sps_extension_present_flag
            let sps_range_extension_flag = r.flag()?;
            let sps_multilayer_extension_flag = r.flag()?;
            sps_3d_extension_flag = r.flag()?;
            let sps_scc_extension_flag = r.flag()?;
            r.skip(4)?; // sps_extension_4bits: ignored
            if sps_range_extension_flag {
                range_extension = SpsRangeExtension {
                    transform_skip_rotation_enabled_flag: r.flag()?,
                    transform_skip_context_enabled_flag: r.flag()?,
                    implicit_rdpcm_enabled_flag: r.flag()?,
                    explicit_rdpcm_enabled_flag: r.flag()?,
                    extended_precision_processing_flag: r.flag()?,
                    intra_smoothing_disabled_flag: r.flag()?,
                    high_precision_offsets_enabled_flag: r.flag()?,
                    persistent_rice_adaptation_enabled_flag: r.flag()?,
                    cabac_bypass_alignment_enabled_flag: r.flag()?,
                };
            }
            if sps_multilayer_extension_flag {
                inter_view_mv_vert_constraint_flag = r.flag()?;
            }
            // No profile has both: what follows `sps_3d_extension()` is not read.
            if sps_3d_extension_flag && sps_scc_extension_flag {
                return Err(Error::Unimplemented("3D-HEVC with SCC"));
            }
            if sps_scc_extension_flag {
                let depths = [bit_depth_luma, bit_depth_chroma];
                scc_extension = SpsSccExtension::parse(&mut r, chroma_format_idc, depths)?;
                if layer_id > 0 && scc_extension != SpsSccExtension::default() {
                    return Err(Error::Unimplemented("SCC with other layers"));
                }
            }
        }

        let sps = Self {
            sps_video_parameter_set_id,
            sps_max_sub_layers_minus1: max_sub_layers_minus1 as u8,
            profile_tier_level,
            sps_seq_parameter_set_id,
            chroma_format_idc,
            separate_colour_plane_flag,
            pic_width_in_luma_samples,
            pic_height_in_luma_samples,
            conf_win_offsets,
            bit_depth_luma,
            bit_depth_chroma,
            log2_max_pic_order_cnt_lsb,
            max_num_reorder_pics,
            max_dec_pic_buffering,
            max_latency_increase_plus1,
            log2_min_luma_coding_block_size: log2_min_cb as u8,
            log2_ctb_size: log2_ctb as u8,
            log2_min_luma_transform_block_size: log2_min_tb as u8,
            log2_max_luma_transform_block_size: log2_max_tb as u8,
            max_transform_hierarchy_depth_inter,
            max_transform_hierarchy_depth_intra,
            scaling_list,
            amp_enabled_flag,
            sample_adaptive_offset_enabled_flag,
            pcm,
            st_rps,
            st_rps_num_delta_pocs: num_delta_pocs,
            long_term_ref_pics_present_flag,
            num_long_term_ref_pics_sps,
            lt_ref_pics_sps,
            sps_temporal_mvp_enabled_flag,
            strong_intra_smoothing_enabled_flag,
            vui,
            range_extension,
            scc_extension,
            inter_view_mv_vert_constraint_flag,
            sps_3d_extension_flag,
        };
        let (w, h) = sps.output_size();
        if w == 0 || h == 0 {
            return Err(Error::Invalid("conformance window crops the whole picture"));
        }
        Ok(sps)
    }

    /// `ChromaArrayType`: 0 for monochrome or separate colour planes, else `chroma_format_idc`.
    pub fn chroma_array_type(&self) -> u8 {
        if self.separate_colour_plane_flag {
            0
        } else {
            self.chroma_format_idc
        }
    }

    /// (`SubWidthC`, `SubHeightC`) from Table 6-1.
    pub fn chroma_subsampling(&self) -> (u32, u32) {
        match self.chroma_array_type() {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        }
    }

    /// CTB size in luma samples (`CtbSizeY`).
    pub fn ctb_size(&self) -> u32 {
        1 << self.log2_ctb_size
    }

    /// Picture size in CTBs (`PicWidthInCtbsY`, `PicHeightInCtbsY`).
    pub fn pic_size_in_ctbs(&self) -> (u32, u32) {
        (
            self.pic_width_in_luma_samples.div_ceil(self.ctb_size()),
            self.pic_height_in_luma_samples.div_ceil(self.ctb_size()),
        )
    }

    /// Displayed size, after applying the conformance window.
    pub fn output_size(&self) -> (u32, u32) {
        let (sw, sh) = self.chroma_subsampling();
        let [l, r, t, b] = self.conf_win_offsets;
        let crop_w = sw.saturating_mul(l.saturating_add(r));
        let crop_h = sh.saturating_mul(t.saturating_add(b));
        (
            self.pic_width_in_luma_samples.saturating_sub(crop_w),
            self.pic_height_in_luma_samples.saturating_sub(crop_h),
        )
    }
}

/// Tile layout (§6.5.1), present when `tiles_enabled_flag` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tiles {
    /// Column widths in CTBs, explicit or derived from uniform spacing later.
    pub column_widths: Option<Vec<u32>>,
    /// Row heights in CTBs, explicit or derived from uniform spacing later.
    pub row_heights: Option<Vec<u32>>,
    /// `num_tile_columns_minus1 + 1`.
    pub num_columns: u32,
    /// `num_tile_rows_minus1 + 1`.
    pub num_rows: u32,
    /// `loop_filter_across_tiles_enabled_flag`.
    pub loop_filter_across_tiles_enabled_flag: bool,
}

/// `pps_range_extension()` (§7.3.2.3.2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PpsRangeExtension {
    /// `log2_max_transform_skip_block_size_minus2 + 2`.
    pub log2_max_transform_skip_block_size: u8,
    /// `cross_component_prediction_enabled_flag`.
    pub cross_component_prediction_enabled_flag: bool,
    /// `diff_cu_chroma_qp_offset_depth`, if `chroma_qp_offset_list_enabled_flag`.
    pub diff_cu_chroma_qp_offset_depth: Option<u8>,
    /// `(cb_qp_offset_list[i], cr_qp_offset_list[i])`.
    pub chroma_qp_offset_list: Vec<(i8, i8)>,
    /// `log2_sao_offset_scale_luma`.
    pub log2_sao_offset_scale_luma: u8,
    /// `log2_sao_offset_scale_chroma`.
    pub log2_sao_offset_scale_chroma: u8,
}

/// `sps_scc_extension()` (§7.3.2.2.3): the tools for screen content.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpsSccExtension {
    /// `sps_curr_pic_ref_enabled_flag`.
    pub curr_pic_ref_enabled_flag: bool,
    /// The palette mode, if `palette_mode_enabled_flag`.
    pub palette: Option<PaletteMode>,
    /// `motion_vector_resolution_control_idc`, 0 to 2.
    pub motion_vector_resolution_control_idc: u8,
    /// `intra_boundary_filtering_disabled_flag`.
    pub intra_boundary_filtering_disabled_flag: bool,
}

/// Palettes of a sequence (§7.4.3.2.3).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaletteMode {
    /// `palette_max_size`, 64 at most.
    pub max_size: u8,
    /// `PaletteMaxPredictorSize`, 128 at most.
    pub max_predictor_size: u8,
    /// `sps_palette_predictor_initializer`, by entry.
    pub initializers: Vec<[u16; 3]>,
}

/// Reads `count` initializers of the palette predictor, component after component.
fn palette_initializers(
    r: &mut BitReader<'_>,
    count: u32,
    comps: usize,
    bit_depths: [u8; 2],
) -> Result<Vec<[u16; 3]>, Error> {
    let mut entries = vec![[0; 3]; count as usize];
    for c in 0..comps {
        for entry in &mut entries {
            entry[c] = r.bits(u32::from(bit_depths[usize::from(c > 0)]))? as u16;
        }
    }
    Ok(entries)
}

impl SpsSccExtension {
    fn parse(
        r: &mut BitReader<'_>,
        chroma_format_idc: u8,
        bit_depths: [u8; 2],
    ) -> Result<Self, Error> {
        let curr_pic_ref_enabled_flag = r.flag()?;
        let palette = if r.flag()? {
            // The limits of every profile that has palettes (§A.3.7).
            let max_size = r.ue_max(64, "palette_max_size")?;
            let delta = r.ue_max(128 - max_size, "delta_palette_max_predictor_size")?;
            let max_predictor_size = max_size + delta;
            let initializers = if r.flag()? {
                let last = max_predictor_size
                    .checked_sub(1)
                    .ok_or(Error::Invalid("initializers of an empty palette"))?;
                let count = r.ue_max(last, "sps_num_palette_predictor_initializers_minus1")? + 1;
                let comps = if chroma_format_idc == 0 { 1 } else { 3 };
                palette_initializers(r, count, comps, bit_depths)?
            } else {
                Vec::new()
            };
            Some(PaletteMode {
                max_size: max_size as u8,
                max_predictor_size: max_predictor_size as u8,
                initializers,
            })
        } else {
            None
        };
        let motion_vector_resolution_control_idc = r.bits(2)? as u8;
        if motion_vector_resolution_control_idc == 3 {
            return Err(Error::Invalid("motion_vector_resolution_control_idc is 3"));
        }
        Ok(Self {
            curr_pic_ref_enabled_flag,
            palette,
            motion_vector_resolution_control_idc,
            intra_boundary_filtering_disabled_flag: r.flag()?,
        })
    }
}

/// `pps_scc_extension()` (§7.3.2.3.3): the tools for screen content.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PpsSccExtension {
    /// `pps_curr_pic_ref_enabled_flag`: blocks may be copied from the same picture.
    pub curr_pic_ref_enabled_flag: bool,
    /// `PpsActQpOffsetY`, `PpsActQpOffsetCb` and `PpsActQpOffsetCr`, if
    /// `residual_adaptive_colour_transform_enabled_flag`.
    pub act_qp_offsets: Option<[i8; 3]>,
    /// `pps_slice_act_qp_offsets_present_flag`.
    pub slice_act_qp_offsets_present_flag: bool,
    /// `pps_palette_predictor_initializer`, by entry, instead of those of the SPS.
    pub palette_initializers: Option<Vec<[u16; 3]>>,
}

impl PpsSccExtension {
    fn parse(r: &mut BitReader<'_>, sps: &Sps) -> Result<Self, Error> {
        let mut ext = Self {
            curr_pic_ref_enabled_flag: r.flag()?,
            ..Self::default()
        };
        if ext.curr_pic_ref_enabled_flag && !sps.scc_extension.curr_pic_ref_enabled_flag {
            return Err(Error::Invalid(
                "the PPS refers to the current picture, but not the SPS",
            ));
        }
        if r.flag()? {
            if sps.chroma_array_type() != 3 {
                return Err(Error::Invalid("adaptive colour transform without 4:4:4"));
            }
            ext.slice_act_qp_offsets_present_flag = r.flag()?;
            ext.act_qp_offsets = Some([
                r.se_range(-7, 17, "pps_act_y_qp_offset_plus5")? as i8 - 5,
                r.se_range(-7, 17, "pps_act_cb_qp_offset_plus5")? as i8 - 5,
                r.se_range(-9, 15, "pps_act_cr_qp_offset_plus3")? as i8 - 3,
            ]);
        }
        if r.flag()? {
            let max = sps.scc_extension.palette.as_ref();
            let max = max.map_or(0, |p| u32::from(p.max_predictor_size));
            if max == 0 {
                return Err(Error::Invalid("initializers of an empty palette"));
            }
            let count = r.ue_max(max, "pps_num_palette_predictor_initializers")?;
            let mut entries = Vec::new();
            if count > 0 {
                let monochrome = r.flag()?;
                let mut depths = [0; 2];
                for (depth, of_sps) in depths
                    .iter_mut()
                    .zip([sps.bit_depth_luma, sps.bit_depth_chroma])
                    .take(if monochrome { 1 } else { 2 })
                {
                    *depth = r.ue_max(8, "luma_bit_depth_entry_minus8")? as u8 + 8;
                    if *depth != of_sps {
                        return Err(Error::Invalid("palette entries of another bit depth"));
                    }
                }
                if monochrome != (sps.chroma_format_idc == 0) {
                    return Err(Error::Invalid("palette entries of another chroma format"));
                }
                entries = palette_initializers(r, count, if monochrome { 1 } else { 3 }, depths)?;
            }
            ext.palette_initializers = Some(entries);
        }
        Ok(ext)
    }
}

/// Picture parameter set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pps {
    /// `pps_pic_parameter_set_id` (0..=63).
    pub pps_pic_parameter_set_id: u8,
    /// `pps_seq_parameter_set_id` (0..=15).
    pub pps_seq_parameter_set_id: u8,
    /// `dependent_slice_segments_enabled_flag`.
    pub dependent_slice_segments_enabled_flag: bool,
    /// `output_flag_present_flag`.
    pub output_flag_present_flag: bool,
    /// `num_extra_slice_header_bits`.
    pub num_extra_slice_header_bits: u8,
    /// `sign_data_hiding_enabled_flag`.
    pub sign_data_hiding_enabled_flag: bool,
    /// `cabac_init_present_flag`.
    pub cabac_init_present_flag: bool,
    /// `num_ref_idx_l0_default_active_minus1`.
    pub num_ref_idx_l0_default_active_minus1: u8,
    /// `num_ref_idx_l1_default_active_minus1`.
    pub num_ref_idx_l1_default_active_minus1: u8,
    /// `init_qp_minus26`.
    pub init_qp_minus26: i8,
    /// `constrained_intra_pred_flag`.
    pub constrained_intra_pred_flag: bool,
    /// `transform_skip_enabled_flag`.
    pub transform_skip_enabled_flag: bool,
    /// `diff_cu_qp_delta_depth`, if `cu_qp_delta_enabled_flag` is set.
    pub diff_cu_qp_delta_depth: Option<u8>,
    /// `pps_cb_qp_offset`.
    pub pps_cb_qp_offset: i8,
    /// `pps_cr_qp_offset`.
    pub pps_cr_qp_offset: i8,
    /// `pps_slice_chroma_qp_offsets_present_flag`.
    pub pps_slice_chroma_qp_offsets_present_flag: bool,
    /// `weighted_pred_flag`.
    pub weighted_pred_flag: bool,
    /// `weighted_bipred_flag`.
    pub weighted_bipred_flag: bool,
    /// `transquant_bypass_enabled_flag`.
    pub transquant_bypass_enabled_flag: bool,
    /// Tile layout, if `tiles_enabled_flag` is set.
    pub tiles: Option<Tiles>,
    /// `entropy_coding_sync_enabled_flag` (wavefront parallel processing).
    pub entropy_coding_sync_enabled_flag: bool,
    /// `pps_loop_filter_across_slices_enabled_flag`.
    pub pps_loop_filter_across_slices_enabled_flag: bool,
    /// `deblocking_filter_override_enabled_flag`.
    pub deblocking_filter_override_enabled_flag: bool,
    /// `pps_deblocking_filter_disabled_flag`.
    pub pps_deblocking_filter_disabled_flag: bool,
    /// `pps_beta_offset_div2`.
    pub pps_beta_offset_div2: i8,
    /// `pps_tc_offset_div2`.
    pub pps_tc_offset_div2: i8,
    /// Scaling lists overriding the SPS ones, if `pps_scaling_list_data_present_flag` is set.
    pub scaling_list: Option<ScalingList>,
    /// `lists_modification_present_flag`.
    pub lists_modification_present_flag: bool,
    /// `log2_parallel_merge_level_minus2 + 2`.
    pub log2_parallel_merge_level: u8,
    /// `slice_segment_header_extension_present_flag`.
    pub slice_segment_header_extension_present_flag: bool,
    /// Range extension (defaults when absent).
    pub range_extension: PpsRangeExtension,
    /// Tools for screen content, all off when absent.
    pub scc_extension: PpsSccExtension,
    /// `poc_reset_info_present_flag` from `pps_multilayer_extension()` (§F.7.3.2.3.2).
    pub poc_reset_info_present_flag: bool,
    /// `pps_multilayer_extension()` has the pictures of other layers changed before they are
    /// references (offsets, phases, colour mapping), or takes their scaling lists: this is SHVC,
    /// not implemented.
    pub changes_reference_layers: bool,
    /// `pps_3d_extension_flag`, as [`Sps::sps_3d_extension_flag`].
    pub pps_3d_extension_flag: bool,
}

impl Pps {
    /// Parses a PPS RBSP. The SPS it refers to is needed to validate some ranges.
    pub fn parse(rbsp: &[u8], sps_list: &[Option<Sps>; 16]) -> Result<Self, Error> {
        let mut r = BitReader::new(rbsp);
        let pps_pic_parameter_set_id = r.ue_max(63, "pps_pic_parameter_set_id")? as u8;
        let pps_seq_parameter_set_id = r.ue_max(15, "pps_seq_parameter_set_id")? as u8;
        let sps = sps_list[usize::from(pps_seq_parameter_set_id)]
            .as_ref()
            .ok_or(Error::Invalid("PPS refers to a missing SPS"))?;
        let dependent_slice_segments_enabled_flag = r.flag()?;
        let output_flag_present_flag = r.flag()?;
        let num_extra_slice_header_bits = r.bits(3)? as u8;
        let sign_data_hiding_enabled_flag = r.flag()?;
        let cabac_init_present_flag = r.flag()?;
        let num_ref_idx_l0_default_active_minus1 =
            r.ue_max(14, "num_ref_idx_l0_default_active_minus1")? as u8;
        let num_ref_idx_l1_default_active_minus1 =
            r.ue_max(14, "num_ref_idx_l1_default_active_minus1")? as u8;
        let qp_bd_offset = 6 * (i32::from(sps.bit_depth_luma) - 8);
        let init_qp_minus26 = r.se_range(-(26 + qp_bd_offset), 25, "init_qp_minus26")? as i8;
        let constrained_intra_pred_flag = r.flag()?;
        let transform_skip_enabled_flag = r.flag()?;
        let diff_cu_qp_delta_depth = if r.flag()? {
            let max = u32::from(sps.log2_ctb_size - sps.log2_min_luma_coding_block_size);
            Some(r.ue_max(max, "diff_cu_qp_delta_depth")? as u8)
        } else {
            None
        };
        let pps_cb_qp_offset = r.se_range(-12, 12, "pps_cb_qp_offset")? as i8;
        let pps_cr_qp_offset = r.se_range(-12, 12, "pps_cr_qp_offset")? as i8;
        let pps_slice_chroma_qp_offsets_present_flag = r.flag()?;
        let weighted_pred_flag = r.flag()?;
        let weighted_bipred_flag = r.flag()?;
        let transquant_bypass_enabled_flag = r.flag()?;
        let tiles_enabled_flag = r.flag()?;
        let entropy_coding_sync_enabled_flag = r.flag()?;

        let tiles = if tiles_enabled_flag {
            let (w_ctbs, h_ctbs) = sps.pic_size_in_ctbs();
            let num_columns = r.ue_max(w_ctbs - 1, "num_tile_columns_minus1")? + 1;
            let num_rows = r.ue_max(h_ctbs - 1, "num_tile_rows_minus1")? + 1;
            let uniform_spacing_flag = r.flag()?;
            let (mut column_widths, mut row_heights) = (None, None);
            if !uniform_spacing_flag {
                let mut read_sizes = |n: u32, total: u32, what| -> Result<Vec<u32>, Error> {
                    let mut sizes = Vec::with_capacity(n as usize);
                    let mut used = 0u32;
                    for _ in 0..n - 1 {
                        let s = r.ue()? + 1;
                        used = used
                            .checked_add(s)
                            .filter(|&u| u < total)
                            .ok_or(Error::Invalid(what))?;
                        sizes.push(s);
                    }
                    sizes.push(total - used);
                    Ok(sizes)
                };
                column_widths = Some(read_sizes(
                    num_columns,
                    w_ctbs,
                    "tile columns exceed picture width",
                )?);
                row_heights = Some(read_sizes(
                    num_rows,
                    h_ctbs,
                    "tile rows exceed picture height",
                )?);
            }
            Some(Tiles {
                column_widths,
                row_heights,
                num_columns,
                num_rows,
                loop_filter_across_tiles_enabled_flag: r.flag()?,
            })
        } else {
            None
        };

        let pps_loop_filter_across_slices_enabled_flag = r.flag()?;
        let (mut deblocking_filter_override_enabled_flag, mut pps_deblocking_filter_disabled_flag) =
            (false, false);
        let (mut pps_beta_offset_div2, mut pps_tc_offset_div2) = (0, 0);
        if r.flag()? {
            // deblocking_filter_control_present_flag
            deblocking_filter_override_enabled_flag = r.flag()?;
            pps_deblocking_filter_disabled_flag = r.flag()?;
            if !pps_deblocking_filter_disabled_flag {
                pps_beta_offset_div2 = r.se_range(-6, 6, "pps_beta_offset_div2")? as i8;
                pps_tc_offset_div2 = r.se_range(-6, 6, "pps_tc_offset_div2")? as i8;
            }
        }
        let scaling_list = if r.flag()? {
            Some(ScalingList::parse(&mut r)?)
        } else {
            None
        };
        let lists_modification_present_flag = r.flag()?;
        let log2_parallel_merge_level = r.ue_max(
            u32::from(sps.log2_ctb_size) - 2,
            "log2_parallel_merge_level_minus2",
        )? as u8
            + 2;
        let slice_segment_header_extension_present_flag = r.flag()?;

        let mut range_extension = PpsRangeExtension {
            log2_max_transform_skip_block_size: 2,
            ..Default::default()
        };
        let mut scc_extension = PpsSccExtension::default();
        let mut poc_reset_info_present_flag = false;
        let mut changes_reference_layers = false;
        let mut pps_3d_extension_flag = false;
        if r.flag()? {
            // pps_extension_present_flag
            let pps_range_extension_flag = r.flag()?;
            let pps_multilayer_extension_flag = r.flag()?;
            pps_3d_extension_flag = r.flag()?;
            let pps_scc_extension_flag = r.flag()?;
            r.skip(4)?; // pps_extension_4bits: ignored
            if pps_range_extension_flag {
                if transform_skip_enabled_flag {
                    range_extension.log2_max_transform_skip_block_size =
                        r.ue_max(3, "log2_max_transform_skip_block_size_minus2")? as u8 + 2;
                }
                range_extension.cross_component_prediction_enabled_flag = r.flag()?;
                if r.flag()? {
                    // chroma_qp_offset_list_enabled_flag
                    let max = u32::from(sps.log2_ctb_size - sps.log2_min_luma_coding_block_size);
                    range_extension.diff_cu_chroma_qp_offset_depth =
                        Some(r.ue_max(max, "diff_cu_chroma_qp_offset_depth")? as u8);
                    let len = r.ue_max(5, "chroma_qp_offset_list_len_minus1")? + 1;
                    for _ in 0..len {
                        let cb = r.se_range(-12, 12, "cb_qp_offset_list")? as i8;
                        let cr = r.se_range(-12, 12, "cr_qp_offset_list")? as i8;
                        range_extension.chroma_qp_offset_list.push((cb, cr));
                    }
                }
                let max_luma = u32::from(sps.bit_depth_luma.saturating_sub(10));
                let max_chroma = u32::from(sps.bit_depth_chroma.saturating_sub(10));
                range_extension.log2_sao_offset_scale_luma =
                    r.ue_max(max_luma, "log2_sao_offset_scale_luma")? as u8;
                range_extension.log2_sao_offset_scale_chroma =
                    r.ue_max(max_chroma, "log2_sao_offset_scale_chroma")? as u8;
            }
            if pps_multilayer_extension_flag {
                poc_reset_info_present_flag = r.flag()?;
                // The base layer decodes even if the rest is damaged.
                changes_reference_layers = changes_reference_layers_in(&mut r).unwrap_or(true);
            }
            // The extension for screen content comes last: what precedes it must be read whole.
            if pps_scc_extension_flag && (pps_3d_extension_flag || changes_reference_layers) {
                return Err(Error::Unimplemented("SCC with other layers"));
            }
            if pps_scc_extension_flag {
                scc_extension = PpsSccExtension::parse(&mut r, sps)?;
            }
        }

        Ok(Self {
            pps_pic_parameter_set_id,
            pps_seq_parameter_set_id,
            dependent_slice_segments_enabled_flag,
            output_flag_present_flag,
            num_extra_slice_header_bits,
            sign_data_hiding_enabled_flag,
            cabac_init_present_flag,
            num_ref_idx_l0_default_active_minus1,
            num_ref_idx_l1_default_active_minus1,
            init_qp_minus26,
            constrained_intra_pred_flag,
            transform_skip_enabled_flag,
            diff_cu_qp_delta_depth,
            pps_cb_qp_offset,
            pps_cr_qp_offset,
            pps_slice_chroma_qp_offsets_present_flag,
            weighted_pred_flag,
            weighted_bipred_flag,
            transquant_bypass_enabled_flag,
            tiles,
            entropy_coding_sync_enabled_flag,
            pps_loop_filter_across_slices_enabled_flag,
            deblocking_filter_override_enabled_flag,
            pps_deblocking_filter_disabled_flag,
            pps_beta_offset_div2,
            pps_tc_offset_div2,
            scaling_list,
            lists_modification_present_flag,
            log2_parallel_merge_level,
            slice_segment_header_extension_present_flag,
            range_extension,
            scc_extension,
            poc_reset_info_present_flag,
            changes_reference_layers,
            pps_3d_extension_flag,
        })
    }
}

/// Reads `pps_multilayer_extension()` (§F.7.3.2.3.4) after its first flag: see
/// [`Pps::changes_reference_layers`]. It stops where the answer is known to be yes.
fn changes_reference_layers_in(r: &mut BitReader<'_>) -> Result<bool, Error> {
    // pps_infer_scaling_list_flag
    if r.flag()? {
        return Ok(true);
    }
    for _ in 0..r.ue_max(62, "num_ref_loc_offsets")? {
        r.bits(6)?; // ref_loc_offset_layer_id
        // scaled_ref_layer_offset_present_flag, then ref_region_offset_present_flag
        for _ in 0..2 {
            if r.flag()? {
                for _ in 0..4 {
                    if r.se()? != 0 {
                        return Ok(true);
                    }
                }
            }
        }
        // resample_phase_set_present_flag
        if r.flag()? {
            return Ok(true);
        }
    }
    r.flag() // colour_mapping_enabled_flag
}

/// All active parameter sets, indexed by their ID.
#[derive(Debug, Clone, Default)]
pub struct ParameterSets {
    /// VPS by `vps_video_parameter_set_id`.
    pub vps: [Option<Vps>; 16],
    /// SPS by `sps_seq_parameter_set_id`.
    pub sps: [Option<Sps>; 16],
    /// PPS by `pps_pic_parameter_set_id`.
    pub pps: Vec<Option<Pps>>,
    /// RBSP of each VPS, for skipping byte-identical repeats.
    vps_rbsp: [Option<Vec<u8>>; 16],
    /// RBSP of each PPS with the ID of its SPS, kept to parse it again when that SPS arrives
    /// or changes: a PPS may be sent before its SPS, and is interpreted with the SPS active
    /// when it is used.
    pps_rbsp: Vec<Option<(u8, Vec<u8>)>>,
    /// RBSP of each multilayer SPS with `(vps_id, layer_id)`, kept to re-parse it when its VPS
    /// arrives or changes.
    sps_rbsp: [Option<(u8, u8, Vec<u8>)>; 16],
}

fn is_cancelled(cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>) -> bool {
    cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
}

fn extract_vps_id(rbsp: &[u8]) -> Result<usize, Error> {
    let mut r = BitReader::new(rbsp);
    Ok(r.bits(4)? as usize)
}

fn extract_sps_id(rbsp: &[u8], layer_id: u8) -> Result<usize, Error> {
    let mut r = BitReader::new(rbsp);
    let _vps_id = r.bits(4)?;
    let ext_or_max_sl = r.bits(3)?;
    if layer_id != 0 && ext_or_max_sl == 7 {
        return Ok(r.ue_max(15, "sps_seq_parameter_set_id")? as usize);
    }
    let _temporal_id_nesting = r.flag()?;
    profile_tier_level(&mut r, true, ext_or_max_sl)?;
    Ok(r.ue_max(15, "sps_seq_parameter_set_id")? as usize)
}

fn extract_pps_id(rbsp: &[u8]) -> Result<usize, Error> {
    let mut r = BitReader::new(rbsp);
    Ok(r.ue_max(63, "pps_pic_parameter_set_id")? as usize)
}

impl ParameterSets {
    /// Parses a parameter set NAL unit and stores it. Other NAL units are ignored.
    /// Returns whether the NAL unit was a parameter set.
    pub fn add(&mut self, nal: &crate::nal::NalUnit<'_>) -> Result<bool, Error> {
        let mut pending_sps = 0u16;
        let mut pending_pps = 0u64;
        let added = self.add_deferred(nal, &mut pending_sps, &mut pending_pps)?;
        self.resolve_pending(pending_sps, pending_pps);
        Ok(added)
    }

    /// Parses a contiguous batch of raw NAL units (such as an `hvcC` array or Annex B header
    /// prefix), keeping only the last VPS/SPS/PPS per ID so repeated or overwritten parameter
    /// sets cannot trigger quadratic re-parsing, and honouring `cancel`.
    #[doc(hidden)]
    pub fn add_raw_units<'a>(
        &mut self,
        units: impl IntoIterator<Item = &'a [u8]>,
        base_only: bool,
        cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<(), Error> {
        use crate::nal::{NalHeader, NalUnit, NalUnitType, is_read, unescape_rbsp};

        let mut last_vps: [Option<&'a [u8]>; 16] = [None; 16];
        let mut last_sps_base: [Option<&'a [u8]>; 16] = [None; 16];
        let mut last_sps_ext: [Option<&'a [u8]>; 16] = [None; 16];
        let mut last_pps_base: [Option<&'a [u8]>; 64] = [None; 64];
        let mut last_pps_ext: [Option<&'a [u8]>; 64] = [None; 64];
        let mut prev_sps: Option<&'a [u8]> = None;
        let mut prev_pps: Option<&'a [u8]> = None;

        for (idx, raw) in units.into_iter().enumerate() {
            if idx & 255 == 0 && is_cancelled(cancel) {
                return Err(Error::Cancelled);
            }
            if !is_read(raw) {
                continue;
            }
            let header = NalHeader::parse(raw)?;
            if base_only && header.layer_id != 0 {
                continue;
            }
            match header.unit_type {
                NalUnitType::Vps => {
                    if let Some(&b) = raw.get(2) {
                        last_vps[usize::from(b >> 4)] = Some(raw);
                    }
                }
                NalUnitType::Sps => {
                    if prev_sps == Some(raw) {
                        continue;
                    }
                    prev_sps = Some(raw);
                    let prefix = unescape_rbsp(&raw[2..raw.len().min(192)]);
                    match extract_sps_id(&prefix, header.layer_id) {
                        Ok(id) if header.layer_id == 0 => last_sps_base[id] = Some(raw),
                        Ok(id) => last_sps_ext[id] = Some(raw),
                        Err(_) if header.layer_id > 0 => {}
                        Err(e) => return Err(e),
                    }
                }
                NalUnitType::Pps => {
                    if prev_pps == Some(raw) {
                        continue;
                    }
                    prev_pps = Some(raw);
                    let prefix = unescape_rbsp(&raw[2..raw.len().min(8)]);
                    match extract_pps_id(&prefix) {
                        Ok(id) if header.layer_id == 0 => last_pps_base[id] = Some(raw),
                        Ok(id) => last_pps_ext[id] = Some(raw),
                        Err(_) if header.layer_id > 0 => {}
                        Err(e) => return Err(e),
                    }
                }
                _ => {}
            }
        }

        let mut pending_sps = 0u16;
        let mut pending_pps = 0u64;
        let mut last = last_vps
            .into_iter()
            .chain(last_sps_base)
            .chain(last_sps_ext)
            .chain(last_pps_base)
            .chain(last_pps_ext)
            .flatten();
        let added = last.try_for_each(|raw| {
            if is_cancelled(cancel) {
                return Err(Error::Cancelled);
            }
            self.add_deferred(&NalUnit::parse(raw)?, &mut pending_sps, &mut pending_pps)
                .map(|_| ())
        });
        // Even after an error: a PPS read with the SPS before would not fit the new one.
        self.resolve_pending(pending_sps, pending_pps);
        added
    }

    /// Parses a contiguous batch of already-unescaped NAL units (e.g. leading parameter sets
    /// before the first slice of a picture), keeping only the last VPS/SPS/PPS per ID and
    /// honouring `cancel`.
    #[doc(hidden)]
    pub fn add_nals_batch<'a>(
        &mut self,
        nals: impl IntoIterator<Item = &'a crate::nal::NalUnit<'a>>,
        cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<(), Error> {
        use crate::nal::NalUnitType;

        let mut last_vps: [Option<&'a crate::nal::NalUnit<'a>>; 16] = [None; 16];
        let mut last_sps_base: [Option<&'a crate::nal::NalUnit<'a>>; 16] = [None; 16];
        let mut last_sps_ext: [Option<&'a crate::nal::NalUnit<'a>>; 16] = [None; 16];
        let mut last_pps_base: [Option<&'a crate::nal::NalUnit<'a>>; 64] = [None; 64];
        let mut last_pps_ext: [Option<&'a crate::nal::NalUnit<'a>>; 64] = [None; 64];
        let mut prev_sps: Option<(u8, &'a [u8])> = None;
        let mut prev_pps: Option<(u8, &'a [u8])> = None;

        for (idx, nal) in nals.into_iter().enumerate() {
            if idx & 255 == 0 && is_cancelled(cancel) {
                return Err(Error::Cancelled);
            }
            match nal.header.unit_type {
                NalUnitType::Vps => {
                    if let Ok(id) = extract_vps_id(&nal.rbsp) {
                        last_vps[id] = Some(nal);
                    }
                }
                NalUnitType::Sps => {
                    let key = (nal.header.layer_id, &*nal.rbsp);
                    if prev_sps == Some(key) {
                        continue;
                    }
                    prev_sps = Some(key);
                    match extract_sps_id(&nal.rbsp, nal.header.layer_id) {
                        Ok(id) if nal.header.layer_id == 0 => last_sps_base[id] = Some(nal),
                        Ok(id) => last_sps_ext[id] = Some(nal),
                        Err(_) if nal.header.layer_id > 0 => {}
                        Err(e) => return Err(e),
                    }
                }
                NalUnitType::Pps => {
                    let key = (nal.header.layer_id, &*nal.rbsp);
                    if prev_pps == Some(key) {
                        continue;
                    }
                    prev_pps = Some(key);
                    match extract_pps_id(&nal.rbsp) {
                        Ok(id) if nal.header.layer_id == 0 => last_pps_base[id] = Some(nal),
                        Ok(id) => last_pps_ext[id] = Some(nal),
                        Err(_) if nal.header.layer_id > 0 => {}
                        Err(e) => return Err(e),
                    }
                }
                _ => {}
            }
        }

        let mut pending_sps = 0u16;
        let mut pending_pps = 0u64;
        let mut last = last_vps
            .into_iter()
            .chain(last_sps_base)
            .chain(last_sps_ext)
            .chain(last_pps_base)
            .chain(last_pps_ext)
            .flatten();
        let added = last.try_for_each(|nal| {
            if is_cancelled(cancel) {
                return Err(Error::Cancelled);
            }
            self.add_deferred(nal, &mut pending_sps, &mut pending_pps)
                .map(|_| ())
        });
        // Even after an error: a PPS read with the SPS before would not fit the new one.
        self.resolve_pending(pending_sps, pending_pps);
        added
    }

    /// The PPS that `slice` names and its SPS, from the parameter sets of the base layer sent
    /// before it (`leading`), else from `base`. All slices of a picture name the same PPS (H.265
    /// §7.4.7.1), so the others stay unparsed: a tiny picture, repeated in a grid, may come with a
    /// long list of them.
    pub(crate) fn of_picture<'a>(
        base: Option<&Self>,
        leading: impl Iterator<Item = &'a crate::nal::NalUnit<'a>> + Clone,
        slice: &crate::nal::NalUnit<'_>,
        cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Self, Error> {
        use crate::nal::NalUnitType;

        let last = |unit_type, id, id_of: fn(&[u8]) -> Result<usize, Error>| {
            let mut found = None;
            for (idx, nal) in leading.clone().enumerate() {
                if idx & 255 == 0 && is_cancelled(cancel) {
                    return Err(Error::Cancelled);
                }
                if nal.header.unit_type == unit_type && id_of(&nal.rbsp)? == id {
                    found = Some(nal);
                }
            }
            Ok(found)
        };

        let mut r = BitReader::new(&slice.rbsp);
        r.flag()?; // first_slice_segment_in_pic_flag
        if matches!(slice.header.unit_type, NalUnitType::IrapSlice(_)) {
            r.flag()?; // no_output_of_prior_pics_flag
        }
        let pps_id = r.ue_max(63, "slice_pic_parameter_set_id")? as usize;
        let new_pps = last(NalUnitType::Pps, pps_id, extract_pps_id)?;
        let stored = base.and_then(|b| b.pps_rbsp.get(pps_id)?.as_ref());
        let pps_rbsp = match (new_pps, stored) {
            (Some(nal), _) => &nal.rbsp[..],
            (None, Some((_, rbsp))) => &rbsp[..],
            (None, None) => return Err(Error::Invalid("missing PPS")),
        };
        let mut r = BitReader::new(pps_rbsp);
        r.ue_max(63, "pps_pic_parameter_set_id")?;
        let sps_id = r.ue_max(15, "pps_seq_parameter_set_id")? as usize;
        let new_sps = last(NalUnitType::Sps, sps_id, |rbsp| extract_sps_id(rbsp, 0))?;

        let mut sets = Self::default();
        sets.sps[sps_id] = match new_sps {
            Some(nal) => Some(Sps::parse(&nal.rbsp)?),
            None => base.and_then(|b| b.sps[sps_id].clone()),
        };
        if sets.sps[sps_id].is_none() {
            return Err(Error::Invalid("missing SPS"));
        }
        sets.pps.resize(pps_id + 1, None);
        sets.pps[pps_id] = match base.and_then(|b| b.pps.get(pps_id)?.as_ref()) {
            Some(pps) if new_pps.is_none() && new_sps.is_none() => Some(pps.clone()),
            _ => Some(Pps::parse(pps_rbsp, &sets.sps)?),
        };
        Ok(sets)
    }

    fn add_deferred(
        &mut self,
        nal: &crate::nal::NalUnit<'_>,
        pending_sps: &mut u16,
        pending_pps: &mut u64,
    ) -> Result<bool, Error> {
        match self.add_checked_deferred(nal, pending_sps, pending_pps) {
            // The base layer decodes without them: only `decode_layers` misses a damaged one.
            Err(_)
                if nal.header.unit_type == crate::nal::NalUnitType::Vps
                    || nal.header.layer_id > 0 =>
            {
                Ok(true)
            }
            added => added,
        }
    }

    fn add_checked_deferred(
        &mut self,
        nal: &crate::nal::NalUnit<'_>,
        pending_sps: &mut u16,
        pending_pps: &mut u64,
    ) -> Result<bool, Error> {
        use crate::nal::NalUnitType;
        match nal.header.unit_type {
            NalUnitType::Vps => {
                let id = extract_vps_id(&nal.rbsp)?;
                if self.vps[id].is_some() && self.vps_rbsp[id].as_deref() == Some(&*nal.rbsp) {
                    return Ok(true);
                }
                let vps = Vps::parse(&nal.rbsp)?;
                let vps_id = vps.vps_video_parameter_set_id;
                self.vps[usize::from(vps_id)] = Some(vps);
                self.vps_rbsp[usize::from(vps_id)] = Some(nal.rbsp.to_vec());
                for (sps_id, raw) in self.sps_rbsp.iter().enumerate() {
                    if let Some((v_id, layer_id, _)) = raw
                        && *v_id == vps_id
                        && *layer_id != 0
                    {
                        *pending_sps |= 1u16 << sps_id;
                    }
                }
            }
            NalUnitType::Sps => {
                let mut r = crate::bitreader::BitReader::new(&nal.rbsp);
                let vps_id = r.bits(4)? as u8;
                let ext_or_max_sl = r.bits(3)?;
                let needs_vps = nal.header.layer_id != 0 && ext_or_max_sl == 7;
                if needs_vps && self.vps[usize::from(vps_id)].is_none() {
                    // Store RBSP to parse once the VPS arrives; record ID if available.
                    if let Ok(id) = r.ue_max(15, "sps_seq_parameter_set_id") {
                        self.sps_rbsp[id as usize] =
                            Some((vps_id, nal.header.layer_id, nal.rbsp.to_vec()));
                        *pending_sps &= !(1u16 << id);
                    }
                    return Ok(true);
                }
                if let Ok(id) = extract_sps_id(&nal.rbsp, nal.header.layer_id)
                    && self.sps[id].is_some()
                    && let Some((prev_vps, prev_layer, prev_rbsp)) = &self.sps_rbsp[id]
                    && *prev_vps == vps_id
                    && *prev_layer == nal.header.layer_id
                    && prev_rbsp.as_slice() == &*nal.rbsp
                {
                    *pending_sps &= !(1u16 << id);
                    return Ok(true);
                }
                let sps = Sps::parse_with_vps(&nal.rbsp, nal.header.layer_id, &self.vps)?;
                let id = sps.sps_seq_parameter_set_id;
                self.sps_rbsp[usize::from(id)] =
                    Some((vps_id, nal.header.layer_id, nal.rbsp.to_vec()));
                self.sps[usize::from(id)] = Some(sps);
                *pending_sps &= !(1u16 << id);
                for (pps_id, raw) in self.pps_rbsp.iter().enumerate() {
                    if let Some((sps_id, _)) = raw
                        && *sps_id == id
                    {
                        *pending_pps |= 1u64 << pps_id;
                    }
                }
            }
            NalUnitType::Pps => {
                let mut r = crate::bitreader::BitReader::new(&nal.rbsp);
                let id = r.ue_max(63, "pps_pic_parameter_set_id")? as usize;
                let sps_id = r.ue_max(15, "pps_seq_parameter_set_id")? as u8;
                if self.pps.len() <= id {
                    self.pps.resize(id + 1, None);
                    self.pps_rbsp.resize(id + 1, None);
                }
                if self.pps[id].is_some()
                    && (*pending_pps & (1u64 << id)) == 0
                    && let Some((prev_sps, prev_rbsp)) = &self.pps_rbsp[id]
                    && *prev_sps == sps_id
                    && prev_rbsp.as_slice() == &*nal.rbsp
                {
                    return Ok(true);
                }
                // Without its SPS yet, the PPS is parsed when the SPS arrives.
                self.pps[id] = if self.sps[usize::from(sps_id)].is_some() {
                    Some(Pps::parse(&nal.rbsp, &self.sps)?)
                } else {
                    None
                };
                self.pps_rbsp[id] = Some((sps_id, nal.rbsp.to_vec()));
                *pending_pps &= !(1u64 << id);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Reads again the sets that wait for another one, 16 SPS and 64 PPS at most.
    fn resolve_pending(&mut self, pending_sps: u16, mut pending_pps: u64) {
        for sps_id in 0..16 {
            if (pending_sps & (1u16 << sps_id)) == 0 {
                continue;
            }
            let reparsed = if let Some((_, layer_id, rbsp)) = &self.sps_rbsp[sps_id]
                && *layer_id != 0
            {
                Sps::parse_with_vps(rbsp, *layer_id, &self.vps).ok()
            } else {
                None
            };
            if let Some(sps) = reparsed {
                self.sps[sps_id] = Some(sps);
                for (pps_id, raw) in self.pps_rbsp.iter().enumerate() {
                    if let Some((s_id, _)) = raw
                        && *s_id == sps_id as u8
                    {
                        pending_pps |= 1u64 << pps_id;
                    }
                }
            }
        }
        for pps_id in 0..self.pps_rbsp.len().min(64) {
            if (pending_pps & (1u64 << pps_id)) == 0 {
                continue;
            }
            if let Some((_, rbsp)) = &self.pps_rbsp[pps_id] {
                self.pps[pps_id] = Pps::parse(rbsp, &self.sps).ok();
            }
        }
    }

    /// Returns the VPS referenced by `sps`, if present.
    pub fn vps_of(&self, sps: &Sps) -> Option<&Vps> {
        self.vps[usize::from(sps.sps_video_parameter_set_id)].as_ref()
    }

    /// Returns a PPS and the SPS it refers to.
    pub fn get(&self, pps_id: usize) -> Result<(&Pps, &Sps), Error> {
        let pps = self
            .pps
            .get(pps_id)
            .and_then(Option::as_ref)
            .ok_or(Error::Invalid("missing PPS"))?;
        let sps = self.sps[usize::from(pps.pps_seq_parameter_set_id)]
            .as_ref()
            .ok_or(Error::Invalid("missing SPS"))?;
        Ok((pps, sps))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testutil::BitWriter;

    pub(crate) fn ptl(w: &mut BitWriter) {
        w.bits(0, 2).bit(false).bits(1, 5).bits(0x6000_0000, 32);
        w.bits(0, 4 + 43 + 1).bits(93, 8);
    }

    /// A small SPS: 4:2:0, 64×48 cropped to 62×46, 8 bits, CTB 32, no tools.
    pub(crate) fn small_sps() -> Vec<u8> {
        let mut w = BitWriter::default();
        w.bits(0, 4).bits(0, 3).bit(true);
        ptl(&mut w);
        w.ue(0).ue(1).ue(64).ue(48);
        w.bit(true).ue(0).ue(1).ue(0).ue(1); // conformance window: right 1, bottom 1 (×2)
        w.ue(0).ue(0).ue(4);
        w.bit(true).ue(0).ue(0).ue(0);
        w.ue(0).ue(2).ue(0).ue(3).ue(1).ue(1); // CB 8..32, TB 4..32
        w.bit(false).bit(false).bit(true).bit(false); // scaling, amp, sao, pcm
        w.ue(1).ue(1).ue(0).ue(0).bit(true); // one st_ref_pic_set: 1 negative pic, used
        w.bit(false).bit(false).bit(true); // long term, tmvp, strong smoothing
        w.bit(false).bit(false); // vui, extension
        w.finish()
    }

    #[test]
    fn bit_depths_of_a_rep_format() {
        let parse = |luma: u32, chroma: u32| {
            let mut w = BitWriter::default();
            w.bits(64, 16).bits(64, 16).bit(true).bits(1, 2);
            w.bits(luma - 8, 4).bits(chroma - 8, 4).bit(false);
            parse_rep_format(&mut BitReader::new(&w.finish()), None).map(|f| f.bit_depth_luma)
        };
        assert_eq!(parse(16, 16), Ok(16));
        assert!(parse(17, 8).is_err() && parse(8, 23).is_err());
    }

    #[test]
    fn parses_small_sps() {
        let sps = Sps::parse(&small_sps()).unwrap();
        assert_eq!(sps.chroma_format_idc, 1);
        assert_eq!(
            (
                sps.pic_width_in_luma_samples,
                sps.pic_height_in_luma_samples
            ),
            (64, 48)
        );
        assert_eq!(sps.output_size(), (62, 46));
        assert_eq!(sps.ctb_size(), 32);
        assert_eq!(sps.pic_size_in_ctbs(), (2, 2));
        assert_eq!(
            (
                sps.log2_min_luma_transform_block_size,
                sps.log2_max_luma_transform_block_size
            ),
            (2, 5)
        );
        assert!(sps.sample_adaptive_offset_enabled_flag);
        assert!(sps.strong_intra_smoothing_enabled_flag);
        assert_eq!(sps.st_rps_num_delta_pocs, vec![1]);
    }

    #[test]
    fn rejects_huge_picture_size() {
        // Width 0xFFFF_FFF0 would overflow PicSizeInCtbsY and size a 1 GB tile list.
        let mut w = BitWriter::default();
        w.bits(0, 4).bits(0, 3).bit(true);
        ptl(&mut w);
        w.ue(0).ue(1).ue(0xFFFF_FFF0).ue(48);
        w.bits(0, 32);
        assert_eq!(
            Sps::parse(&w.finish()).unwrap_err(),
            Error::Invalid("picture size above 65536")
        );
    }

    #[test]
    fn parses_pps_with_tiles() {
        let mut sps_list: [Option<Sps>; 16] = Default::default();
        sps_list[0] = Some(Sps::parse(&small_sps()).unwrap());
        let mut w = BitWriter::default();
        w.ue(3)
            .ue(0)
            .bit(false)
            .bit(false)
            .bits(0, 3)
            .bit(true)
            .bit(false);
        w.ue(0).ue(0).se(-4).bit(false).bit(true);
        w.bit(true).ue(1); // cu_qp_delta, depth 1
        w.se(2).se(-3).bit(false).bit(false).bit(false).bit(false);
        w.bit(true).bit(false); // tiles, no wpp
        w.ue(1).ue(0).bit(false).ue(0).bit(true); // 2 columns (1 + 1 CTB), 1 row
        w.bit(true).bit(true).bit(false).bit(false).se(-2).se(3); // deblocking
        w.bit(false).bit(false).ue(0).bit(false).bit(false);
        let pps = Pps::parse(&w.finish(), &sps_list).unwrap();
        assert_eq!(pps.pps_pic_parameter_set_id, 3);
        assert_eq!(pps.init_qp_minus26, -4);
        assert_eq!(pps.diff_cu_qp_delta_depth, Some(1));
        assert_eq!((pps.pps_cb_qp_offset, pps.pps_cr_qp_offset), (2, -3));
        let tiles = pps.tiles.unwrap();
        assert_eq!(tiles.column_widths, Some(vec![1, 1]));
        assert_eq!(tiles.row_heights, Some(vec![2]));
        assert_eq!((pps.pps_beta_offset_div2, pps.pps_tc_offset_div2), (-2, 3));
    }

    #[test]
    fn pps_requires_its_sps() {
        let mut w = BitWriter::default();
        w.ue(0).ue(5);
        let sps_list: [Option<Sps>; 16] = Default::default();
        assert!(Pps::parse(&w.finish(), &sps_list).is_err());
    }

    #[test]
    fn scaling_list_prediction_and_explicit_values() {
        let mut w = BitWriter::default();
        // sizeId 0: matrix 0 explicit (16 deltas: first +2 -> 10, then 0), others copy previous.
        w.bit(true).se(2);
        for _ in 1..16 {
            w.se(0);
        }
        for _ in 1..6 {
            w.bit(false).ue(1);
        }
        // sizeId 1, 2: all default (delta 0).
        for _ in 0..12 {
            w.bit(false).ue(0);
        }
        // sizeId 3: matrix 0 default, matrix 3 copies matrix 0.
        w.bit(false).ue(0).bit(false).ue(1);
        let s = ScalingList::parse(&mut BitReader::new(&w.finish())).unwrap();
        assert_eq!(s.lists[0][0], vec![10; 16]);
        assert_eq!(s.lists[0][5], vec![10; 16]);
        assert_eq!(s.lists[1][3], DEFAULT_INTER_8X8.to_vec());
        assert_eq!(s.lists[3][3], DEFAULT_INTRA_8X8.to_vec());
    }

    #[test]
    fn rejects_bad_ctb_size() {
        let mut w = BitWriter::default();
        w.bits(0, 4).bits(0, 3).bit(true);
        ptl(&mut w);
        w.ue(0).ue(1).ue(64).ue(48).bit(false);
        w.ue(0).ue(0).ue(4).bit(true).ue(0).ue(0).ue(0);
        w.ue(0).ue(0).ue(0).ue(1); // CTB 8x8: forbidden
        assert!(Sps::parse(&w.finish()).is_err());
    }

    #[test]
    fn parses_vui_timing_hrd_and_field_flags() {
        let mut w = BitWriter::default();
        w.bits(0, 4).bits(0, 3).bit(true);
        ptl(&mut w);
        w.ue(0).ue(1).ue(64).ue(48).bit(false);
        w.ue(0).ue(0).ue(4);
        w.bit(true).ue(0).ue(0).ue(0);
        w.ue(0).ue(2).ue(0).ue(3).ue(1).ue(1);
        w.bit(false).bit(false).bit(false).bit(false);
        w.ue(0).bit(false).bit(false).bit(false);
        // vui_parameters_present_flag = 1
        w.bit(true);
        w.bit(false).bit(false).bit(false).bit(false); // ar, overscan, video_sig, chroma_loc
        w.bit(true).bit(true).bit(true); // neutral_chroma, field_seq, frame_field_info
        w.bit(false); // default_display_window
        // timing info: 1001 / 60000
        w.bit(true).bits(1001, 32).bits(60000, 32);
        w.bit(true).ue(0); // poc_proportional_to_timing, num_ticks_poc_diff_one_minus1
        // hrd_parameters(common=1, max_sub_layers=0)
        w.bit(true);
        w.bit(true).bit(false).bit(false); // nal_hrd=1, vcl_hrd=0, sub_pic=0
        w.bits(2, 4).bits(3, 4); // bit_rate_scale, cpb_size_scale
        w.bits(15, 5).bits(7, 5).bits(5, 5); // init, au, dpb delay lengths
        w.bit(true).ue(0).ue(0); // fixed_pic_rate_general, elemental_duration, cpb_cnt_minus1
        w.ue(100).ue(200).bit(true); // sub_layer_hrd (1 entry, cbr=1)
        w.bit(false); // bitstream_restriction_flag
        w.bit(false); // sps_extension_present_flag

        let sps = Sps::parse(&w.finish()).unwrap();
        let vui = sps.vui.unwrap();
        assert!(vui.neutral_chroma_indication_flag);
        assert!(vui.field_seq_flag);
        assert!(vui.frame_field_info_present_flag);
        let timing = vui.timing_info.unwrap();
        assert_eq!(timing.frame_rate(), Some((60000, 1001)));
        assert_eq!(timing.num_ticks_poc_diff_one_minus1, Some(0));
        let hrd = vui.hrd.unwrap();
        assert!(hrd.nal_hrd_parameters_present_flag);
        assert!(!hrd.vcl_hrd_parameters_present_flag);
        assert_eq!(hrd.initial_cpb_removal_delay_length_minus1, 15);
        assert_eq!(hrd.au_cpb_removal_delay_length_minus1, 7);
        assert_eq!(hrd.dpb_output_delay_length_minus1, 5);
        assert_eq!(hrd.sub_layers.len(), 1);
        assert!(hrd.sub_layers[0].fixed_pic_rate_general_flag);
    }

    pub(crate) fn mv_hevc_vps(width: u32, height: u32, default_ref_active: bool) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.bits(0, 4); // vps_id = 0
        w.bit(true).bit(true); // base_layer_internal, base_layer_available
        w.bits(1, 6); // vps_max_layers_minus1 = 1 (2 layers)
        w.bits(0, 3); // vps_max_sub_layers_minus1 = 0
        w.bit(true); // vps_temporal_id_nesting_flag
        w.bits(0xFFFF, 16);
        ptl(&mut w);
        w.bit(true).ue(1).ue(0).ue(0); // ordering info: dpb=2, reorder=0, latency=0
        w.bits(1, 6); // vps_max_layer_id = 1
        w.ue(1); // vps_num_layer_sets_minus1 = 1 (2 layer sets: {0}, {0,1})
        w.bit(true).bit(true); // layer_id_included_flag[1][0..=1]
        // vps_timing_info_present_flag = 1
        w.bit(true).bits(1, 32).bits(30, 32).bit(false).ue(0);
        // vps_extension_flag = 1 + align with 1-bits (§7.3.2.1)
        w.bit(true);
        while !w.is_aligned() {
            w.bit(true);
        }
        // vps_extension()
        w.bits(93, 8); // profile_tier_level(0, 0): general_level_idc = 93
        w.bit(false); // splitting_flag = 0
        for sm in 0..16 {
            w.bit(sm == 1); // scalability_mask_flag: view order index only
        }
        w.bits(0, 3); // dimension_id_len_minus1[0] = 0 -> 1 bit
        w.bit(false); // vps_nuh_layer_id_present_flag = 0 (layer_id_in_nuh[1] = 1)
        w.bits(1, 1); // dimension_id[1][0] = 1 (view order idx 1)
        w.bits(2, 4); // view_id_len = 2
        w.bits(0, 2).bits(1, 2); // view_id_val = [0, 1]
        w.bit(true); // direct_dependency_flag[1][0] = 1
        w.bit(false).bit(false).bit(default_ref_active);
        w.ue(1); // vps_num_profile_tier_level_minus1 = 1
        // num_add_olss = 0, default_output_layer_idc = 0 (all layers output)
        w.ue(0).bits(0, 2);
        // OLS 1 uses layer_set 1 (layers 0 and 1), both necessary -> 1 bit ptl idx each
        w.bits(0, 1).bits(1, 1);
        // vps_num_rep_formats_minus1 = 0
        w.ue(0);
        w.bits(width, 16).bits(height, 16);
        w.bit(true).bits(1, 2).bits(0, 4).bits(0, 4); // 4:2:0, 8-bit
        w.bit(false); // conformance_window_vps_flag
        w.bit(false); // max_one_active_ref_layer_flag
        w.bit(true); // vps_poc_lsb_aligned_flag
        // dpb_size() (§F.7.3.2.1.3) for OLS 1 (max_sub_layers_minus1=0, 2 necessary layers)
        w.bit(false); // sub_layer_flag_info_present_flag[1]
        w.ue(1).ue(1); // max_vps_dec_pic_buffering_minus1[1][0..=1][0]
        w.ue(0).ue(0); // max_vps_num_reorder_pics, max_vps_latency_increase_plus1
        w.ue(0); // direct_dep_type_len_minus2 = 0 (2 bits)
        w.bit(true).bits(2, 2); // direct_dependency_all_layers_flag=1, type=2
        w.ue(0); // vps_non_vui_extension_length = 0
        w.bit(false); // vps_vui_present_flag = 0
        w.bit(false); // vps_extension2_flag = 0
        w.finish()
    }

    /// An SPS of layer 1, with ID 1, that takes its size from [`mv_hevc_vps`]
    /// (`sps_ext_or_max_sub_layers_minus1` is 7).
    fn layer_sps() -> Vec<u8> {
        let mut w = BitWriter::default();
        w.bits(0, 4).bits(7, 3); // vps_id=0, MultiLayerExtSpsFlag=1
        w.ue(1); // sps_seq_parameter_set_id = 1
        w.bit(false); // update_rep_format_flag = 0
        w.ue(4); // log2_max_pic_order_cnt_lsb_minus4 = 4 (8 bits)
        w.ue(0).ue(2).ue(0).ue(3).ue(1).ue(1); // CB 8..32, TB 4..32
        w.bit(false).bit(false).bit(true).bit(false); // scaling, amp, sao, pcm
        w.ue(0).bit(false).bit(false).bit(false); // 0 st_rps, lt, tmvp, strong smoothing
        w.bit(false); // vui = 0
        w.bit(true).bit(false).bit(true).bits(0, 6); // sps_ext, range=0, multilayer=1
        w.bit(true); // inter_view_mv_vert_constraint_flag = 1
        w.finish()
    }

    #[test]
    fn parses_mv_hevc_vps_and_multilayer_sps() {
        let vps_rbsp = mv_hevc_vps(64, 48, false);
        let vps = Vps::parse(&vps_rbsp).unwrap();
        assert_eq!(vps.max_layers, 2);
        assert_eq!(vps.timing_info.unwrap().frame_rate(), Some((30, 1)));
        let ext = vps.extension.as_ref().unwrap();
        assert_eq!(ext.layer_ids, vec![0, 1]);
        assert_eq!(ext.direct_ref_layer_ids(1), &[0]);
        assert_eq!(ext.view_order_of(1), 1);
        assert_eq!(ext.view_id_of(0), 0);
        assert_eq!(ext.view_id_of(1), 1);
        assert!(ext.vps_poc_lsb_aligned_flag);

        let mut vps_list: [Option<Vps>; 16] = Default::default();
        vps_list[0] = Some(vps);
        let sps = Sps::parse_with_vps(&layer_sps(), 1, &vps_list).unwrap();
        assert_eq!(sps.sps_seq_parameter_set_id, 1);
        assert_eq!(
            (
                sps.pic_width_in_luma_samples,
                sps.pic_height_in_luma_samples
            ),
            (64, 48)
        );
        assert_eq!((sps.bit_depth_luma, sps.bit_depth_chroma), (8, 8));
        assert_eq!(sps.max_dec_pic_buffering, 2);
        assert!(sps.inter_view_mv_vert_constraint_flag);
    }

    #[test]
    fn view_ids_split_the_inter_layer_references() {
        let mut ext = Vps::parse(&mv_hevc_vps(64, 48, false))
            .unwrap()
            .extension
            .unwrap();
        // Left view, right view, then the middle one between them: its right reference is on the
        // other side of the base view, so in the other set, though it is coded before.
        ext.layer_ids = vec![0, 1, 2];
        ext.view_order_idx = vec![0, 1, 2];
        ext.view_ids = vec![0, 2, 1];
        ext.aux_ids = vec![0; 3];
        ext.depth_layers = vec![false; 3];
        assert_eq!(
            (ext.alpha_layer(), ext.view_layers()),
            (None, vec![0, 1, 2])
        );
        ext.depth_layers[1] = true;
        assert_eq!(ext.view_layers(), [0, 2]);
        assert!(ext.in_inter_layer0(1, 0));
        assert!(ext.in_inter_layer0(2, 0));
        assert!(!ext.in_inter_layer0(2, 1));
    }

    #[test]
    fn parses_an_apple_alpha_vps_with_an_added_layer_set() {
        let nal = [
            0x40, 0x01, 0x0c, 0x11, 0xff, 0xff, 0x01, 0x60, 0, 0, 3, 0, 0xb0, 0, 0, 3, 0, 0, 3, 0,
            0x5a, 0x17, 0x06, 0xff, 0x5a, 0x08, 0x00, 0x08, 0x30, 0x28, 0x53, 0x81, 0x40, 0x00,
            0xf0, 0x50, 0x07, 0x17, 0xa4,
        ];
        let nal = crate::nal::NalUnit::parse(&nal).unwrap();
        let vps = Vps::parse(&nal.rbsp).unwrap();
        let ext = vps.extension.unwrap();
        assert_eq!(
            (&ext.layer_ids[..], &ext.aux_ids[..]),
            (&[0, 1][..], &[0, 1][..])
        );
        assert_eq!(ext.alpha_layer(), Some(1));
        assert_eq!(ext.view_layers(), [0]);
    }

    #[test]
    fn refuses_unsupported_extensions_by_name() {
        // `small_sps` with its last flag, sps_extension_present_flag, set, and these extensions.
        let sps = |flags: u32, tools: u32| {
            let mut w = BitWriter::default();
            w.bits(0, 4).bits(0, 3).bit(true);
            ptl(&mut w);
            w.ue(0).ue(1).ue(64).ue(48).bit(false).ue(0).ue(0).ue(4);
            w.bit(true).ue(0).ue(0).ue(0);
            w.ue(0).ue(2).ue(0).ue(3).ue(1).ue(1).bits(0b0010, 4);
            w.ue(0).bits(0, 3).bit(false).bit(true);
            w.bits(flags, 8).bits(tools, 5);
            Sps::parse(&w.finish())
        };
        let unimplemented = |sps: Result<Sps, Error>, what: &str| match sps {
            Err(Error::Unimplemented(name)) => assert!(name.contains(what), "{name}"),
            other => panic!("{what}: {other:?}"),
        };
        // The base layer does not use the tools of 3D-HEVC.
        assert!(sps(0b0010_0000, 0).unwrap().sps_3d_extension_flag);
        unimplemented(sps(0b0011_0000, 0), "3D-HEVC");
        // Without a tool, the extension for screen content changes nothing.
        let none = sps(0b0001_0000, 0).unwrap().scc_extension;
        assert_eq!(none, SpsSccExtension::default());

        // Three colour planes coded apart have the same depth.
        let mut w = BitWriter::default();
        w.bits(0, 4).bits(0, 3).bit(true);
        ptl(&mut w);
        w.ue(0).ue(3).bit(true).ue(64).ue(48).bit(false).ue(0).ue(1);
        unimplemented(Sps::parse(&w.finish()), "separate colour planes");
    }

    #[test]
    fn parses_pps_poc_reset_info_present_flag() {
        let mut sps_list: [Option<Sps>; 16] = Default::default();
        sps_list[0] = Some(Sps::parse(&small_sps()).unwrap());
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
        w.bit(true).bit(false).bit(true).bits(0, 6); // pps_ext, range=0, multilayer=1
        w.bit(true); // poc_reset_info_present_flag = 1
        let pps = |multilayer: &dyn Fn(&mut BitWriter)| {
            let mut w = w.clone();
            multilayer(&mut w);
            Pps::parse(&w.finish(), &sps_list).unwrap()
        };
        let unused = pps(&|w| {
            w.bit(false).ue(0).bit(false);
        });
        assert!(unused.slice_segment_header_extension_present_flag);
        assert!(unused.poc_reset_info_present_flag);
        assert!(!unused.changes_reference_layers);
        // Offsets of 0 for one layer, then one that is not 0.
        for (offset, changes) in [(0, false), (-3, true)] {
            let pps = pps(&|w| {
                w.bit(false).ue(1).bits(0, 6).bit(false);
                w.bit(true).se(0).se(0).se(offset).se(0);
                w.bit(false).bit(false);
            });
            assert_eq!(pps.changes_reference_layers, changes);
        }
        // The scaling lists of another layer, phases, and a colour mapping.
        let inferred = pps(&|w| {
            w.bit(true).bits(0, 6);
        });
        let phases = pps(&|w| {
            w.bit(false).ue(1).bits(0, 6).bit(false).bit(false);
            w.bit(true).ue(0).ue(0).ue(8).ue(8).bit(false);
        });
        let mapping = pps(&|w| {
            w.bit(false).ue(0).bit(true);
        });
        assert!(
            [inferred, phases, mapping]
                .iter()
                .all(|p| p.changes_reference_layers)
        );
    }

    /// An SPS whose fields next to a limit of §7.4.3.2 can be set.
    struct Fields {
        id: u32,
        max_sub_layers_minus1: u32,
        chroma_format_idc: u32,
        size: (u32, u32),
        /// Conformance window: left, right, top, bottom.
        window: [u32; 4],
        bit_depths: (u32, u32),
        buffering_minus1: u32,
        /// Minimum size, minus 3 for coding blocks and 2 for transform blocks, then the maximum
        /// size minus the minimum one.
        coding: (u32, u32),
        transform: (u32, u32),
        depths: (u32, u32),
        pcm_bit_depths: Option<(u32, u32)>,
        /// `sps_scc_extension()`, in binary.
        scc: Option<&'static str>,
    }

    impl Default for Fields {
        fn default() -> Self {
            Self {
                id: 0,
                max_sub_layers_minus1: 0,
                chroma_format_idc: 1,
                size: (64, 64),
                window: [0; 4],
                bit_depths: (8, 8),
                buffering_minus1: 0,
                coding: (0, 2),
                transform: (0, 3),
                depths: (3, 3),
                pcm_bit_depths: None,
                scc: None,
            }
        }
    }

    impl Fields {
        fn parse(&self) -> Result<Sps, Error> {
            Sps::parse(&self.rbsp())
        }

        fn rbsp(&self) -> Vec<u8> {
            let mut w = BitWriter::default();
            w.bits(0, 4).bits(self.max_sub_layers_minus1, 3).bit(true);
            ptl(&mut w);
            if self.max_sub_layers_minus1 > 0 {
                w.bits(0, 16); // No sub-layer has a profile or a level.
            }
            w.ue(self.id).ue(self.chroma_format_idc);
            if self.chroma_format_idc == 3 {
                w.bit(false); // separate_colour_plane_flag
            }
            w.ue(self.size.0).ue(self.size.1).bit(true);
            for o in self.window {
                w.ue(o);
            }
            w.ue(self.bit_depths.0 - 8).ue(self.bit_depths.1 - 8).ue(4);
            w.bit(false).ue(self.buffering_minus1).ue(0).ue(0);
            w.ue(self.coding.0).ue(self.coding.1);
            w.ue(self.transform.0).ue(self.transform.1);
            w.ue(self.depths.0).ue(self.depths.1);
            w.bit(false).bit(false).bit(false); // scaling, amp, sao
            w.bit(self.pcm_bit_depths.is_some());
            if let Some((luma, chroma)) = self.pcm_bit_depths {
                w.bits(luma - 1, 4).bits(chroma - 1, 4);
                w.ue(0).ue(0).bit(false);
            }
            w.ue(0).bit(false).bit(false).bit(false).bit(false); // st_rps, lt, tmvp, strong, vui
            w.bit(self.scc.is_some());
            if let Some(scc) = self.scc {
                w.bits(0b0001_0000, 8);
                write_binary(&mut w, scc);
            }
            w.finish()
        }
    }

    #[test]
    fn sps_values_are_accepted_up_to_their_limit() {
        let base = Fields::default;
        let accepted = |f: Fields| f.parse().unwrap();
        let refused = |f: Fields| assert!(matches!(f.parse(), Err(Error::Invalid(_))));

        let sps = accepted(Fields {
            max_sub_layers_minus1: 6,
            ..base()
        });
        assert_eq!(sps.max_dec_pic_buffering, 1);
        refused(Fields {
            max_sub_layers_minus1: 7,
            ..base()
        });
        assert_eq!(
            accepted(Fields {
                buffering_minus1: 4,
                ..base()
            })
            .max_dec_pic_buffering,
            5
        );

        accepted(Fields {
            size: (65536, 64),
            ..base()
        });
        accepted(Fields {
            size: (64, 65536),
            ..base()
        });
        for size in [
            (65544, 64),
            (64, 65544),
            (0, 64),
            (64, 0),
            (60, 64),
            (64, 60),
        ] {
            refused(Fields { size, ..base() });
        }
        assert_eq!(
            accepted(Fields {
                window: [31, 0, 0, 31],
                ..base()
            })
            .output_size(),
            (2, 2)
        );
        for window in [[31, 1, 0, 0], [0, 0, 1, 31]] {
            refused(Fields { window, ..base() });
        }

        // Transform blocks smaller than the coding blocks, of 32 samples at most.
        refused(Fields {
            transform: (1, 2),
            depths: (0, 0),
            ..base()
        });
        refused(Fields {
            transform: (0, 3),
            coding: (0, 1),
            depths: (0, 0),
            ..base()
        });
        accepted(Fields {
            transform: (0, 2),
            coding: (0, 1),
            depths: (2, 2),
            ..base()
        });
        refused(Fields {
            depths: (4, 0),
            ..base()
        });
        refused(Fields {
            depths: (0, 4),
            ..base()
        });

        for depths in [(9, 8), (8, 9)] {
            let pcm_bit_depths = Some(depths);
            refused(Fields {
                pcm_bit_depths,
                ..base()
            });
            accepted(Fields {
                pcm_bit_depths,
                bit_depths: depths,
                ..base()
            });
        }

        // The tools for screen content: `ue(v)` codes of 64 and 65 have 6 zeros first.
        let scc = |scc| Fields {
            scc: Some(scc),
            ..base()
        };
        let ext = accepted(scc("1 0 10 1")).scc_extension;
        assert!(ext.curr_pic_ref_enabled_flag && ext.intra_boundary_filtering_disabled_flag);
        assert_eq!(ext.motion_vector_resolution_control_idc, 2);
        refused(scc("0 0 11 0"));
        // Palettes of 64 entries, and 64 more for the predictor; one entry more is refused.
        let ext = accepted(scc("0 1 0000001000001 0000001000001 0 00 0")).scc_extension;
        let palette = ext.palette.unwrap();
        assert_eq!((palette.max_size, palette.max_predictor_size), (64, 128));
        refused(scc("0 1 0000001000010 1 0 00 0"));
        refused(scc("0 1 0000001000001 0000001000010 0 00 0"));
        // Two initializers of a palette of 2, component after component.
        let two = "0 1 011 1 1 010 00000001 00000010 00000011 00000100 00000101 00000110 00 0";
        let palette = accepted(scc(two)).scc_extension.palette.unwrap();
        assert_eq!(palette.initializers, [[1, 3, 5], [2, 4, 6]]);
        refused(scc("0 1 011 1 1 011 00000001 00000010 00000011 00 0"));
        refused(scc("0 1 1 1 1 1 00000001 00000010 00000011 00 0"));
    }

    /// Writes the digits of `bits`; spaces only make it easier to read.
    fn write_binary(w: &mut BitWriter, bits: &str) {
        for bit in bits.chars().filter(|&c| c != ' ') {
            w.bit(bit == '1');
        }
    }

    /// A PPS for an SPS of 2×2 coding tree blocks of 32 samples, coding blocks from 8 samples.
    #[derive(Default)]
    struct PpsFields {
        id: u32,
        sps_id: u32,
        init_qp_minus26: i32,
        cu_qp_delta_depth: Option<u32>,
        /// Columns and rows, minus 1, then the width of the first column, minus 1, or `None` for
        /// tiles of the same size.
        tiles: Option<(u32, u32, Option<u32>)>,
        parallel_merge_level_minus2: u32,
        chroma_qp_offset_depth: Option<u32>,
        /// `pps_scc_extension()`, in binary, and the format of the picture and
        /// `sps_scc_extension()` that it is for.
        scc: Option<(&'static str, u32, &'static str)>,
    }

    impl PpsFields {
        fn parse(&self) -> Result<Pps, Error> {
            let mut sps: [Option<Sps>; 16] = Default::default();
            sps[0] = Some(match self.scc {
                Some((_, chroma_format_idc, scc)) => Fields {
                    chroma_format_idc,
                    size: (64, 64),
                    coding: (0, 2),
                    scc: Some(scc),
                    ..Fields::default()
                }
                .parse()
                .unwrap(),
                None => Sps::parse(&small_sps()).unwrap(),
            });
            Pps::parse(&self.rbsp(), &sps)
        }

        fn rbsp(&self) -> Vec<u8> {
            let mut w = BitWriter::default();
            w.ue(self.id)
                .ue(self.sps_id)
                .bits(0, 7)
                .ue(0)
                .ue(0)
                .se(self.init_qp_minus26);
            w.bit(false)
                .bit(false)
                .bit(self.cu_qp_delta_depth.is_some());
            if let Some(depth) = self.cu_qp_delta_depth {
                w.ue(depth);
            }
            w.se(0)
                .se(0)
                .bits(0, 4)
                .bit(self.tiles.is_some())
                .bit(false);
            if let Some((columns, rows, width)) = self.tiles {
                w.ue(columns).ue(rows).bit(width.is_none());
                if let Some(width) = width {
                    for _ in 0..columns {
                        w.ue(width);
                    }
                    for _ in 0..rows {
                        w.ue(0);
                    }
                }
                w.bit(false);
            }
            w.bits(0, 4).ue(self.parallel_merge_level_minus2).bit(false);
            w.bit(true).bits(0b1001_0000, 8).bit(false);
            w.bit(self.chroma_qp_offset_depth.is_some());
            if let Some(depth) = self.chroma_qp_offset_depth {
                w.ue(depth).ue(0).se(0).se(0);
            }
            w.ue(0).ue(0);
            write_binary(&mut w, self.scc.map_or("000", |(scc, ..)| scc));
            w.finish()
        }
    }

    #[test]
    fn pps_values_are_accepted_up_to_their_limit() {
        let base = PpsFields::default;
        let accepted = |f: PpsFields| f.parse().unwrap();
        let refused = |f: PpsFields| assert!(matches!(f.parse(), Err(Error::Invalid(_))));

        for init_qp_minus26 in [-26, 25] {
            accepted(PpsFields {
                init_qp_minus26,
                ..base()
            });
        }
        for init_qp_minus26 in [-27, 26] {
            refused(PpsFields {
                init_qp_minus26,
                ..base()
            });
        }
        accepted(PpsFields {
            cu_qp_delta_depth: Some(2),
            ..base()
        });
        refused(PpsFields {
            cu_qp_delta_depth: Some(3),
            ..base()
        });
        accepted(PpsFields {
            chroma_qp_offset_depth: Some(2),
            ..base()
        });
        refused(PpsFields {
            chroma_qp_offset_depth: Some(3),
            ..base()
        });
        accepted(PpsFields {
            parallel_merge_level_minus2: 3,
            ..base()
        });
        refused(PpsFields {
            parallel_merge_level_minus2: 4,
            ..base()
        });

        let tiles = accepted(PpsFields {
            tiles: Some((1, 1, Some(0))),
            ..base()
        })
        .tiles
        .unwrap();
        assert_eq!(tiles.column_widths, Some(vec![1, 1]));
        // One column or row too many, then a column that leaves nothing for the next one.
        for tiles in [(2, 0, None), (0, 2, None), (1, 0, Some(1))] {
            refused(PpsFields {
                tiles: Some(tiles),
                ..base()
            });
        }
        const ALL: &str = "1 1 011 010 0 00 0";
        let scc = |pps, format, sps| PpsFields {
            scc: Some((pps, format, sps)),
            ..base()
        };
        // The three offsets of the colour transform: 5, 5 and 3 less than what is coded.
        let ext = accepted(scc("1 1 1 00110 00111 1 0", 3, ALL)).scc_extension;
        assert!(ext.curr_pic_ref_enabled_flag && ext.slice_act_qp_offsets_present_flag);
        assert_eq!(ext.act_qp_offsets, Some([-2, -8, -3]));
        accepted(scc("0 1 0 00000100010 1 1 0", 3, ALL)); // 17 - 5
        refused(scc("0 1 0 00000100100 1 1 0", 3, ALL)); // 18 - 5
        // Without what they need in the SPS.
        refused(scc("0 1 0 1 1 1 0", 1, ALL));
        refused(scc("1 0 0", 1, "0 0 00 0"));
        refused(scc("0 0 1 1", 1, "0 0 00 0"));
        // No initializer at all, two of them, one too many, and those of another format or depth.
        let entries = |pps| {
            let ext = accepted(scc(pps, 1, ALL)).scc_extension;
            ext.palette_initializers.unwrap()
        };
        assert_eq!(entries("0 0 1 1"), [[0; 3]; 0]);
        assert_eq!(
            entries("0 0 1 011 0 1 1 00000001 00000010 00000011 00000100 00000101 00000110"),
            [[1, 3, 5], [2, 4, 6]]
        );
        refused(scc("0 0 1 00101 0 1 1 00000001 00000001 00000001", 1, ALL));
        refused(scc("0 0 1 010 1 1 00000001", 1, ALL));
        refused(scc("0 0 1 010 0 010 1 000000001 00000001 00000001", 1, ALL));
    }

    #[test]
    fn reference_sets_predicted_from_another_one() {
        let pic = |delta_poc, used_by_curr_pic| ShortTermRefPic {
            delta_poc,
            used_by_curr_pic,
        };
        let reference = ShortTermRps {
            negative: vec![pic(-1, true), pic(-4, false)],
            positive: vec![pic(2, true)],
        };
        assert_eq!(reference.num_delta_pocs(), 3);
        let predicted = |delta_rps: i32| {
            let mut w = BitWriter::default();
            w.bit(true)
                .bit(delta_rps < 0)
                .ue(delta_rps.unsigned_abs() - 1);
            // The third picture is kept but not used, the others are used.
            w.bit(true).bit(true).bit(false).bit(true).bit(true);
            let data = w.finish();
            parse_st_ref_pic_set(
                &mut BitReader::new(&data),
                1,
                std::slice::from_ref(&reference),
                false,
            )
            .unwrap()
        };
        // A picture that lands on the current one is dropped, the others are sorted again.
        let set = predicted(-2);
        assert_eq!(set.negative, [pic(-2, true), pic(-3, true), pic(-6, true)]);
        assert_eq!(set.positive, []);
        let set = predicted(4);
        assert_eq!(set.negative, []);
        assert_eq!(set.positive, [pic(3, true), pic(4, true), pic(6, false)]);
    }

    #[test]
    fn hrd_of_both_kinds_with_sub_pictures() {
        let mut w = BitWriter::default();
        w.bit(true).bit(true).bit(true); // NAL, VCL, sub-pictures
        w.bits(0x5_5555, 19).bits(0xA5, 8).bits(0b1010, 4);
        w.bits(11, 5).bits(12, 5).bits(13, 5);
        let values = |w: &mut BitWriter| {
            // Two CPBs, each for the NAL then the VCL parameters.
            for i in 0..4 {
                w.ue(i).ue(i + 5).ue(i + 9).ue(i + 14).bit(i % 2 == 0);
            }
        };
        w.bit(true).ue(3).ue(1); // fixed rate, duration, two CPBs
        values(&mut w);
        w.bit(false).bit(false).bit(false).ue(1); // neither fixed rate nor low delay
        values(&mut w);
        w.bit(false).bit(false).bit(true); // low delay: a single CPB
        for i in 0..2 {
            w.ue(i).ue(1).ue(2).ue(3).bit(true);
        }
        w.bits(0x2A5, 10);
        let data = w.finish();
        let mut r = BitReader::new(&data);
        let hrd = parse_hrd_parameters(&mut r, true, 2).unwrap();
        assert_eq!(r.bits(10), Ok(0x2A5));
        assert!(hrd.sub_pic_hrd_params_present_flag);
        assert_eq!(
            (
                hrd.initial_cpb_removal_delay_length_minus1,
                hrd.au_cpb_removal_delay_length_minus1,
                hrd.dpb_output_delay_length_minus1
            ),
            (11, 12, 13)
        );
        let layers = hrd.sub_layers.iter();
        let layers: Vec<_> = layers
            .map(|l| {
                (
                    l.elemental_duration_in_tc_minus1,
                    l.low_delay_hrd_flag,
                    l.cpb_cnt_minus1,
                )
            })
            .collect();
        assert_eq!(
            layers,
            [(Some(3), false, 1), (None, false, 1), (None, true, 0)]
        );
    }

    #[test]
    fn frame_rate_needs_both_values() {
        let rate = |time_scale, num_units_in_tick| {
            let num_ticks_poc_diff_one_minus1 = None;
            TimingInfo {
                num_units_in_tick,
                time_scale,
                num_ticks_poc_diff_one_minus1,
            }
            .frame_rate()
        };
        assert_eq!(rate(25, 1), Some((25, 1)));
        assert_eq!((rate(0, 1), rate(25, 0)), (None, None));
    }

    #[test]
    fn vui_colours_are_unspecified_unless_sent() {
        let vui = |colours: Option<u32>| {
            let mut w = BitWriter::default();
            w.bit(true).bits(255, 8).bits(0x0004_0003, 32); // sample aspect ratio 4:3
            w.bit(false)
                .bit(true)
                .bits(5, 3)
                .bit(true)
                .bit(colours.is_some());
            if let Some(colours) = colours {
                w.bits(colours, 24);
            }
            w.bits(0, 7);
            parse_vui(&mut BitReader::new(&w.finish()), 0).unwrap()
        };
        let colours = |v: Vui| {
            (
                v.colour_primaries,
                v.transfer_characteristics,
                v.matrix_coeffs,
            )
        };
        assert_eq!(colours(vui(None)), (2, 2, 2));
        assert_eq!(colours(vui(Some(0x09_10_0A))), (9, 16, 10));
    }

    #[test]
    fn scaling_lists_wrap_and_are_copied_from_any_earlier_one() {
        let mut w = BitWriter::default();
        for _ in 0..12 {
            w.bit(false).ue(0); // 4×4 and 8×8: the default lists
        }
        // 16×16: matrix 0 with a DC, going 100, 200, then by steps that pass 256.
        w.bit(true).se(42 - 8).se(58).se(100);
        for _ in 2..64 {
            w.se(57); // 200 + 57 = 257, which is 1, then 58, 115...
        }
        w.bit(false).ue(1).bit(false).ue(2); // 1 copies 0, 2 copies 0
        for _ in 3..6 {
            w.bit(false).ue(0);
        }
        w.bit(true).se(0);
        for _ in 0..64 {
            w.se(0); // 32×32: matrix 0 is 8 everywhere, matrix 3 copies it.
        }
        w.bit(false).ue(1);
        let s = ScalingList::parse(&mut BitReader::new(&w.finish())).unwrap();
        for matrix in 0..3 {
            assert_eq!(s.lists[2][matrix][..5], [100, 200, 1, 58, 115]);
            assert_eq!(s.dc[0][matrix], 42);
            // Chroma of 32×32 blocks takes the lists of 16×16 ones.
            if matrix > 0 {
                assert_eq!(s.lists[3][matrix], s.lists[2][matrix]);
                assert_eq!(s.dc[1][matrix], 42);
            }
        }
        assert_eq!(s.lists[2][3], ScalingList::default_list(2, 3));
        assert_eq!(
            (s.lists[3][0].clone(), s.lists[3][3].clone()),
            (vec![8; 64], vec![8; 64])
        );
        assert_eq!((s.dc[1][0], s.dc[1][3]), (8, 8));
    }

    #[test]
    fn scaling_lists_refuse_a_zero_and_a_missing_reference() {
        let parse = |w: &mut BitWriter| ScalingList::parse(&mut BitReader::new(&w.finish()));
        // 8, 128, then 128 + 128 = 256, which is 0.
        let mut w = BitWriter::default();
        w.bit(true).se(0).se(120).se(-128);
        assert_eq!(
            parse(&mut w),
            Err(Error::Invalid("scaling list coefficient is 0"))
        );
        // 32×32: matrix 3 can only copy matrix 0, one step before it.
        for (delta, valid) in [(1, true), (2, false)] {
            for _ in 0..19 {
                w.bit(false).ue(0);
            }
            w.bit(false).ue(delta);
            assert_eq!(parse(&mut w).is_ok(), valid);
        }
    }

    #[test]
    fn ceil_log2_is_the_bits_of_an_index() {
        for (n, bits) in [
            (0, 0),
            (1, 0),
            (2, 1),
            (3, 2),
            (4, 2),
            (5, 3),
            (8, 3),
            (9, 4),
        ] {
            assert_eq!(ceil_log2(n), bits);
        }
    }

    #[test]
    fn vps_with_several_sub_layers_and_hrds() {
        let vps = |max_sub_layers_minus1: u32| {
            let mut w = BitWriter::default();
            w.bits(3, 4).bit(true).bit(true).bits(0, 6);
            w.bits(max_sub_layers_minus1, 3).bit(true).bits(0xFFFF, 16);
            ptl(&mut w);
            w.bits(0, 16);
            w.bit(false).ue(2).ue(1).ue(0); // ordering
            w.bits(0, 6).ue(0); // one layer set
            w.bit(true).bits(1, 32).bits(30, 32).bit(false);
            w.ue(2); // two HRDs, of which only the second says if it has the common part
            for common in [true, false] {
                w.ue(0);
                if !common {
                    w.bit(false);
                } else {
                    w.bit(false).bit(false);
                }
                for _ in 0..=max_sub_layers_minus1 {
                    w.bit(true).ue(7).ue(0);
                }
            }
            w.bit(false);
            Vps::parse(&w.finish())
        };
        let parsed = vps(6).unwrap();
        assert_eq!(parsed.vps_video_parameter_set_id, 3);
        assert_eq!(
            (parsed.max_dec_pic_buffering, parsed.max_num_reorder_pics),
            (3, 1)
        );
        let sub_layers = parsed.hrd.unwrap().sub_layers;
        assert_eq!(sub_layers.len(), 7);
        assert!(sub_layers.iter().all(|l| l.fixed_pic_rate_general_flag));
        assert!(vps(7).is_err());
    }

    /// `profile_tier_level(0, 0)`: only a level.
    const LEVEL: (u32, u32) = (93, 8);

    /// Four layers of which 0 and 2 stand alone, with every optional part of the extension.
    #[test]
    fn vps_extension_with_four_layers_in_two_trees() {
        let parse = |last_rep_format: u32| {
            let mut w = BitWriter::default();
            w.bits(LEVEL.0, LEVEL.1);
            // The IDs of the layers hold their view in 2 bits, then the dependency in 4.
            w.bit(true).bits(0b0110_0000_0000_0000, 16).bits(2 - 1, 3);
            w.bit(true)
                .bits(0b00_0101, 6)
                .bits(0b00_1010, 6)
                .bits(0b01_0011, 6);
            w.bits(3, 4).bits(0, 3).bits(4, 3).bits(2, 3).bits(6, 3); // view IDs
            // Dependencies: layer 1 on 0, layer 3 on 2.
            w.bit(true).bits(0b00, 2).bits(0b001, 3);
            w.ue(1).bits(2, 2); // one added layer set, with both layers of the second tree
            w.bit(true).bits(0, 4 * 3); // sub_layers_vps_max_minus1
            w.bit(true).bits(0, 2 * 3); // max_tid_il_ref_pics_plus1
            w.bit(true); // default_ref_layers_active_flag
            w.ue(2).bit(false).bits(LEVEL.0, LEVEL.1); // one more profile_tier_level()
            w.ue(1).bits(1, 2); // one added output layer set; the highest layer is output
            w.bits(0, 2 * 2).bit(false); // set 1: two layers needed, alt_output_layer_flag
            w.bits(0b11, 2).bits(0, 2 * 2); // set 2: both are output
            w.bit(true).bits(0b10, 2).bits(0, 2); // set 3, on the layers of set 2: the first one
            w.ue(2); // three formats, the last two with the chroma and depths of the first
            w.bits(64, 16)
                .bits(48, 16)
                .bit(true)
                .bits(1, 2)
                .bits(2, 4)
                .bits(1, 4)
                .bit(false);
            w.bits(32, 16)
                .bits(24, 16)
                .bit(false)
                .bit(true)
                .ue(0)
                .ue(1)
                .ue(2)
                .ue(3);
            w.bits(16, 16).bits(12, 16).bit(false).bit(false);
            w.bit(true).bits(2, 2).bits(1, 2).bits(last_rep_format, 2);
            w.bit(false).bit(true).bit(true); // poc_lsb_not_present_flag of layer 2 only
            w.bits(0x2A5, 10);
            let data = w.finish();
            let mut r = BitReader::new(&data);
            let mut included = vec![false; 20];
            (included[0], included[5]) = (true, true);
            let extension = parse_vps_extension(&mut r, true, 3, 0, 1, &[included])?;
            assert_eq!(r.bits(10), Ok(0x2A5));
            Ok(extension)
        };
        let ext = parse(0).unwrap();
        assert_eq!(ext.layer_ids, [0, 5, 10, 19]);
        assert_eq!(ext.view_order_idx, [0, 1, 2, 3]);
        assert_eq!(ext.view_ids, [0, 4, 2, 6]);
        assert_eq!(ext.direct_ref_layers, [vec![], vec![0], vec![], vec![10]]);
        assert!(ext.default_ref_layers_active_flag && ext.vps_poc_lsb_aligned_flag);
        assert_eq!(ext.poc_lsb_not_present, [false, false, true, false]);
        assert_eq!(ext.layer_rep_format_idx, [0, 2, 1, 0]);
        let format = ext.rep_format_for_layer(10).unwrap();
        assert_eq!(format.conf_win_offsets, [0, 1, 2, 3]);
        assert_eq!((format.bit_depth_luma, format.bit_depth_chroma), (10, 9));
        assert!(matches!(parse(3), Err(Error::Invalid(_))));
    }

    #[test]
    fn vps_extension_with_an_output_set_added_to_two_layers() {
        // Two kinds of dimensions in the 6 bits of the layer ID, the first one of `first` bits.
        let parse = |first: u32| {
            let mut w = BitWriter::default();
            w.bits(LEVEL.0, LEVEL.1);
            w.bit(true)
                .bits(0b0110_0000_0000_0000, 16)
                .bits(first - 1, 3);
            w.bit(false).bits(0, 4); // no layer_id_in_nuh, no view ID
            w.bit(true).bit(false).bit(false).bit(false); // layer 1 on layer 0
            w.ue(1).ue(1).bits(2, 2); // one added output layer set, whose layers are told
            w.bits(0b01, 2).bits(0, 2).bit(false); // the second one, which needs the first one
            w.bits(0b10, 2).bits(0, 1); // the first one alone
            w.ue(0).bits(64, 16).bits(48, 16).bit(true).bits(1, 2);
            w.bits(0, 8).bit(false);
            w.bit(false).bit(true).bits(0x2A5, 10);
            let data = w.finish();
            let mut r = BitReader::new(&data);
            let extension = parse_vps_extension(&mut r, true, 1, 0, 1, &[vec![true, true]])?;
            assert_eq!(r.bits(10), Ok(0x2A5));
            Ok(extension)
        };
        // Without view IDs, those of the layers.
        assert_eq!(parse(5).unwrap().view_ids, [0, 1]);
        assert!(matches!(parse(6), Err(Error::Invalid(_))));
    }

    const VPS: u8 = 32;
    const SPS: u8 = 33;
    const PPS: u8 = 34;

    fn unit(unit_type: u8, layer_id: u8, rbsp: &[u8]) -> Vec<u8> {
        [&[unit_type << 1, layer_id << 3 | 1], rbsp].concat()
    }

    type AddUnits = fn(&mut ParameterSets, &[Vec<u8>]) -> Result<(), Error>;

    /// Adds the units one by one, then by each of the two ways that keep the last of each ID.
    const WAYS: [AddUnits; 3] = [
        |sets, units| {
            for unit in units {
                sets.add(&crate::nal::NalUnit::parse(unit)?)?;
            }
            Ok(())
        },
        |sets, units| sets.add_raw_units(units.iter().map(Vec::as_slice), false, None),
        |sets, units| {
            let parse = |unit| crate::nal::NalUnit::parse(unit).unwrap();
            let nals: Vec<_> = units.iter().map(|unit| parse(unit)).collect();
            sets.add_nals_batch(&nals, None)
        },
    ];

    /// SPS `id`, `width` wide with coding tree blocks of 32 samples.
    fn sps_unit(id: u32, width: u32) -> Vec<u8> {
        let size = (width, 64);
        let fields = Fields {
            id,
            size,
            ..Fields::default()
        };
        unit(SPS, 0, &fields.rbsp())
    }

    /// PPS `id` with two columns of tiles, the second one as wide as SPS `sps_id` leaves it.
    fn pps_rbsp(id: u32, sps_id: u32) -> Vec<u8> {
        let tiles = Some((1, 0, Some(0)));
        PpsFields {
            id,
            sps_id,
            tiles,
            ..PpsFields::default()
        }
        .rbsp()
    }

    fn columns(sets: &ParameterSets, pps_id: usize) -> Option<Vec<u32>> {
        let (pps, _) = sets.get(pps_id).ok()?;
        pps.tiles.as_ref()?.column_widths.clone()
    }

    #[test]
    fn a_pps_follows_its_sps() {
        for add in WAYS {
            // The PPS first: it waits for its SPS.
            let mut sets = ParameterSets::default();
            let pps = |id, sps_id| unit(PPS, 0, &pps_rbsp(id, sps_id));
            add(&mut sets, &[pps(2, 1), pps(3, 4)]).unwrap();
            assert_eq!(columns(&sets, 2), None);
            add(&mut sets, &[sps_unit(1, 64), sps_unit(4, 96)]).unwrap();
            assert_eq!(columns(&sets, 2), Some(vec![1, 1]));
            assert_eq!(columns(&sets, 3), Some(vec![1, 2]));
            // Another size, without the PPS then with it, and a PPS that changes.
            add(&mut sets, &[sps_unit(1, 128)]).unwrap();
            assert_eq!(columns(&sets, 2), Some(vec![1, 3]));
            add(&mut sets, &[sps_unit(1, 160), pps(2, 1)]).unwrap();
            assert_eq!(columns(&sets, 2), Some(vec![1, 4]));
            assert_eq!(columns(&sets, 3), Some(vec![1, 2]));
            add(&mut sets, &[pps(2, 4)]).unwrap();
            assert_eq!(columns(&sets, 2), Some(vec![1, 2]));
        }
    }

    #[test]
    fn a_pps_follows_its_sps_when_another_one_is_damaged() {
        for add in WAYS {
            let mut sets = ParameterSets::default();
            let pps = unit(PPS, 0, &pps_rbsp(2, 1));
            add(&mut sets, &[sps_unit(1, 64), pps.clone()]).unwrap();
            let damaged = unit(PPS, 0, &pps_rbsp(5, 1)[..3]);
            assert!(add(&mut sets, &[sps_unit(1, 128), damaged]).is_err());
            assert_eq!(columns(&sets, 2), Some(vec![1, 3]));
            add(&mut sets, &[pps]).unwrap();
            assert_eq!(columns(&sets, 2), Some(vec![1, 3]));
        }
    }

    #[test]
    fn the_sps_of_a_layer_follows_its_vps() {
        for add in WAYS {
            let mut sets = ParameterSets::default();
            let vps = |width| unit(VPS, 0, &mv_hevc_vps(width, 64, false));
            let layer = [unit(SPS, 1, &layer_sps()), unit(PPS, 1, &pps_rbsp(2, 1))];
            add(&mut sets, &layer).unwrap();
            assert!(sets.sps[1].is_none());
            for (width, last_column) in [(64, 1), (128, 3)] {
                add(&mut sets, &[vps(width)]).unwrap();
                let sps = sets.sps[1].as_ref().unwrap();
                assert_eq!(sps.pic_width_in_luma_samples, width);
                assert_eq!(columns(&sets, 2), Some(vec![1, last_column]));
            }
        }
    }

    #[test]
    fn a_batch_keeps_the_sets_of_every_id() {
        for add in WAYS {
            let mut sets = ParameterSets::default();
            let mut other_vps = mv_hevc_vps(64, 64, false);
            other_vps[0] |= 3 << 4;
            let layer = |id| {
                let fields = Fields {
                    id,
                    ..Fields::default()
                };
                unit(SPS, 1, &fields.rbsp())
            };
            let units = [
                unit(VPS, 0, &mv_hevc_vps(64, 64, false)),
                unit(VPS, 0, &other_vps),
                sps_unit(1, 64),
                sps_unit(2, 64),
                layer(3),
                layer(4),
            ];
            add(&mut sets, &units).unwrap();
            assert!(sets.vps[0].is_some() && sets.vps[3].is_some());
            assert!(sets.sps[1..5].iter().all(Option::is_some));
        }
    }

    #[test]
    fn damaged_sets_of_a_layer_leave_the_base_ones() {
        for add in WAYS {
            // Too short for an ID, or for the rest: they share the IDs of the base layer.
            let damaged = |layer_id| {
                [
                    unit(SPS, layer_id, &[0]),
                    unit(SPS, layer_id, &sps_unit(1, 64)[2..20]),
                    unit(PPS, layer_id, &[0]),
                    unit(PPS, layer_id, &pps_rbsp(2, 1)[..3]),
                ]
            };
            let base = [sps_unit(1, 64), unit(PPS, 0, &pps_rbsp(2, 1))];
            let mut sets = ParameterSets::default();
            add(&mut sets, &[&base[..], &damaged(1)].concat()).unwrap();
            assert_eq!(columns(&sets, 2), Some(vec![1, 1]));
            for unit in damaged(0) {
                assert!(add(&mut sets, &[unit]).is_err());
            }
        }
    }

    #[test]
    fn a_picture_takes_the_sets_sent_with_it() {
        let units = [sps_unit(1, 64), unit(PPS, 0, &pps_rbsp(2, 1))];
        let mut base = ParameterSets::default();
        WAYS[0](&mut base, &units).unwrap();
        let mut w = BitWriter::default();
        let slice = unit(19, 0, &w.bit(true).bit(false).ue(2).finish());
        let columns_with = |leading: &[Vec<u8>]| {
            let parse = |unit| crate::nal::NalUnit::parse(unit).unwrap();
            let nals: Vec<_> = leading.iter().map(|unit| parse(unit)).collect();
            let sets = ParameterSets::of_picture(Some(&base), nals.iter(), &parse(&slice), None);
            columns(&sets.unwrap(), 2)
        };
        assert_eq!(columns_with(&[]), Some(vec![1, 1]));
        assert_eq!(columns_with(&[sps_unit(1, 128)]), Some(vec![1, 3]));
        let pps = unit(PPS, 0, &pps_rbsp(2, 4));
        assert_eq!(columns_with(&[sps_unit(4, 96), pps]), Some(vec![1, 2]));
        let one_tile = PpsFields {
            id: 2,
            sps_id: 1,
            ..PpsFields::default()
        };
        assert_eq!(columns_with(&[unit(PPS, 0, &one_tile.rbsp())]), None);
    }
}
