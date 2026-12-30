//! Random parameter sets.

use crate::bits::{Bits, Random};

/// What the PPS and the slice headers need of the SPS.
#[derive(Debug)]
pub struct Sps {
    pub chroma_format: u32,
    /// A stream of three colour planes coded apart: they are monochrome but for these headers.
    pub apart: bool,
    pub bits_luma: u32,
    pub bits_chroma: u32,
    pub log2_min_cb: u32,
    pub log2_ctb: u32,
    pub scaling_lists: bool,
    pub sao: bool,
    pub long_term: bool,
    pub temporal_mvp: bool,
    pub range_extensions: bool,
    pub high_precision_offsets: bool,
    /// The tools for screen content, if any.
    pub screen: Option<Screen>,
    /// Size in CTBs.
    pub columns: u32,
    pub rows: u32,
}

/// `sps_scc_extension`.
#[derive(Debug, Clone, Copy)]
pub struct Screen {
    pub own_reference: bool,
    /// The largest size of the palettes and of their predictor.
    pub palette: Option<[u32; 2]>,
    /// `motion_vector_resolution_control_idc`.
    pub vector_resolution: u32,
}

/// What the slice headers need of the PPS.
#[derive(Debug)]
pub struct Pps {
    pub dependent_segments: bool,
    pub output_flag: bool,
    pub extra_bits: u32,
    pub cabac_init: bool,
    pub refs: [u32; 2],
    pub init_qp: i32,
    pub chroma_qp: [i32; 2],
    pub slice_chroma_qp: bool,
    pub weighted: bool,
    pub weighted_bi: bool,
    /// Widths of the tile columns and heights of the tile rows, in CTBs.
    pub tile_columns: Vec<u32>,
    pub tile_rows: Vec<u32>,
    pub tiles: bool,
    pub wavefronts: bool,
    pub filter_across_slices: bool,
    pub deblocking_override: bool,
    pub deblocking_off: bool,
    pub list_modification: bool,
    pub header_extension: bool,
    pub chroma_qp_offset_lists: bool,
    /// The picture may be its own reference.
    pub own_reference: bool,
    /// The offsets of the colour transform, when the slices have others too.
    pub transform_qp: Option<[i32; 3]>,
}

/// `profile_tier_level`: the Range Extensions, at a level that allows every size here.
fn profile(b: &mut Bits) {
    b.u(8, 4);
    b.u(32, 1 << 27);
    b.u(24, 0);
    b.u(24, 0);
    b.u(8, 123);
}

pub fn vps() -> Vec<u8> {
    let mut b = Bits::default();
    b.u(4, 0);
    b.u(2, 3);
    b.u(6, 0); // vps_max_layers_minus1
    b.u(3, 0);
    b.flag(true);
    b.u(16, 0xffff);
    profile(&mut b);
    b.flag(true);
    b.ue(15);
    b.ue(8);
    b.ue(0);
    b.u(6, 0);
    b.ue(0);
    b.flag(false); // vps_timing_info_present_flag
    b.flag(false);
    b.end();
    b.bytes
}

/// `scaling_list_data`.
fn scaling_lists(b: &mut Bits, r: &mut Random) {
    for size in 0..4 {
        for matrix in 0..if size == 3 { 2 } else { 6 } {
            if !b.flag(r.percent(50)) {
                b.ue(r.below(matrix + 1)); // The list to copy.
                continue;
            }
            let mut last = 8;
            if size > 1 {
                last = r.between(1, 255);
                b.se(last - 8);
            }
            for _ in 0..if size == 0 { 16 } else { 64 } {
                let value = if r.percent(90) {
                    (last + r.between(-9, 9)).clamp(1, 255)
                } else {
                    r.between(1, 255)
                };
                b.se((value - last + 128).rem_euclid(256) - 128);
                last = value;
            }
        }
    }
}

/// How a colour plane is coded: with two others, or in a monochrome stream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Coded {
    Apart,
    Alone,
}

/// Entries of a palette predictor, component after component.
fn palette(b: &mut Bits, r: &mut Random, sps_bits: &[u32], entries: u32) {
    for &bits in sps_bits {
        for _ in 0..entries {
            b.u(bits, r.below(1 << bits));
        }
    }
}

/// The entries of Cb and Cr, which the planes coded apart do not use.
fn unused(b: &mut Bits, bits: u32, entries: u32) {
    for _ in 0..2 * entries {
        b.u(bits, 1);
    }
}

/// `sps_scc_extension`.
fn screen(b: &mut Bits, r: &mut Random, bits: &[u32], apart: bool) -> Screen {
    let own_reference = b.flag(r.percent(70));
    let palette_mode = b.flag(r.percent(70)).then(|| {
        let largest = r.one_of(&[63, 31, 8, 2, 1, 0]);
        let more = if largest > 0 { r.below(65) } else { 0 };
        b.ue(largest);
        b.ue(more);
        if b.flag(largest > 0 && r.percent(40)) {
            let last = r.below(largest + more);
            b.ue(last);
            palette(b, r, bits, last + 1);
            if apart {
                unused(b, bits[0], last + 1);
            }
        }
        [largest, largest + more]
    });
    let vector_resolution = r.below(3);
    b.u(2, vector_resolution);
    b.flag(r.percent(40)); // intra_boundary_filtering_disabled_flag
    Screen {
        own_reference,
        palette: palette_mode,
        vector_resolution,
    }
}

/// `wide`: any bit depth, up to 16 bits, and the tools for more than 12 bits. `with_screen`: the
/// tools for screen content. `plane`: of a colour plane, coded apart or alone.
pub fn sps(r: &mut Random, wide: bool, with_screen: bool, plane: Option<Coded>) -> (Sps, Vec<u8>) {
    let apart = plane == Some(Coded::Apart);
    let mut b = Bits::default();
    let range_extensions = r.percent(50);
    let chroma_format = if plane.is_some() {
        0
    } else if with_screen {
        r.one_of(&[3, 3, 3, 1, 1, 2, 0])
    } else if range_extensions {
        r.below(4)
    } else {
        r.one_of(&[1, 1, 1, 0, 2, 3])
    };
    let bits_luma = if wide {
        r.between(8, 16) as u32
    } else {
        r.one_of(&[8, 8, 8, 9, 10, 12])
    };
    let bits_chroma = if wide && plane.is_none() && r.percent(60) {
        r.between(8, 16) as u32
    } else {
        bits_luma
    };
    // Sizes of blocks, as logarithms.
    let ctb = r.between(4, 6);
    let min_cb = r.between(3, ctb);
    let min_tb = r.between(2, (min_cb - 1).min(5));
    let max_tb = r.between(min_tb, ctb.min(5));
    let largest = if ctb == 6 { 200 } else { 130 };
    let mut side = || ((r.between(8, largest) as u32) >> min_cb).max(1) << min_cb;
    let (width, height) = (side(), side());

    b.u(4, 0);
    b.u(3, 0);
    b.flag(true);
    profile(&mut b);
    b.ue(0);
    b.ue(if apart { 3 } else { chroma_format });
    if apart || chroma_format == 3 {
        b.flag(apart); // separate_colour_plane_flag
    }
    b.ue(width);
    b.ue(height);
    if b.flag(r.percent(30)) {
        // Conformance window: left, right, top, bottom.
        let sub_width = if matches!(chroma_format, 1 | 2) { 2 } else { 1 };
        let sub_height = if chroma_format == 1 { 2 } else { 1 };
        for size in [width / sub_width, height / sub_height] {
            b.ue(r.below(size.min(5)));
            b.ue(r.below((size / 2).clamp(1, 3)));
        }
    }
    b.ue(bits_luma - 8);
    b.ue(bits_chroma - 8);
    b.ue(4); // 8 bits of picture order count.
    b.flag(true);
    b.ue(15);
    b.ue(8);
    b.ue(0);
    b.ue(min_cb as u32 - 3);
    b.ue((ctb - min_cb) as u32);
    b.ue(min_tb as u32 - 2);
    b.ue((max_tb - min_tb) as u32);
    b.ue(r.below((ctb - min_tb) as u32 + 1)); // Depths of the transform trees.
    b.ue(r.below((ctb - min_tb) as u32 + 1));
    let has_lists = b.flag(r.percent(30));
    if has_lists && b.flag(r.percent(70)) {
        scaling_lists(&mut b, r);
    }
    b.flag(r.percent(60)); // amp_enabled_flag
    let sao = b.flag(r.percent(70));
    if b.flag(r.percent(30)) {
        b.u(4, r.below(bits_luma));
        b.u(4, r.below(bits_chroma));
        let smallest = r.between(min_cb.min(5), ctb.min(5));
        b.ue(smallest as u32 - 3);
        b.ue(r.below((ctb.min(5) - smallest) as u32 + 1));
        b.flag(r.percent(50)); // pcm_loop_filter_disabled_flag
    }
    b.ue(0); // num_short_term_ref_pic_sets: they are in the slice headers.
    let long_term = b.flag(r.percent(40));
    if long_term {
        b.ue(0);
    }
    let temporal_mvp = b.flag(r.percent(70));
    b.flag(r.percent(60)); // strong_intra_smoothing_enabled_flag
    b.flag(false); // vui_parameters_present_flag
    let mut high_precision_offsets = false;
    if b.flag(range_extensions || with_screen) {
        b.u(
            8,
            u32::from(range_extensions) << 7 | u32::from(with_screen) << 4,
        );
    }
    if range_extensions {
        // transform_skip_rotation, transform_skip_context, implicit and explicit rdpcm.
        for _ in 0..4 {
            b.flag(r.percent(50));
        }
        b.flag(wide && r.percent(50)); // extended_precision_processing_flag
        b.flag(r.percent(30)); // intra_smoothing_disabled_flag
        high_precision_offsets = b.flag(r.percent(40));
        b.flag(r.percent(50)); // persistent_rice_adaptation_enabled_flag
        b.flag(wide && r.percent(50)); // cabac_bypass_alignment_enabled_flag
    }
    let planes = if chroma_format == 0 { 1 } else { 3 };
    let bits = &[bits_luma, bits_chroma, bits_chroma][..planes];
    let screen = with_screen.then(|| screen(&mut b, r, bits, apart));
    b.end();
    let sps = Sps {
        chroma_format,
        apart,
        bits_luma,
        bits_chroma,
        log2_min_cb: min_cb as u32,
        log2_ctb: ctb as u32,
        scaling_lists: has_lists,
        sao,
        long_term,
        temporal_mvp,
        range_extensions,
        high_precision_offsets,
        screen,
        columns: width.div_ceil(1 << ctb),
        rows: height.div_ceil(1 << ctb),
    };
    (sps, b.bytes)
}

/// Cuts `n` CTBs into at most 4 tiles.
fn cut(r: &mut Random, n: u32, uniform: bool) -> Vec<u32> {
    let count = r.below(n.min(4)) + 1;
    if uniform {
        return (0..count)
            .map(|i| (i + 1) * n / count - i * n / count)
            .collect();
    }
    let mut sizes = vec![1; count as usize];
    for _ in count..n {
        sizes[r.below(count) as usize] += 1;
    }
    sizes
}

pub fn pps(r: &mut Random, sps: &Sps, id: u32) -> (Pps, Vec<u8>) {
    let mut b = Bits::default();
    b.ue(id);
    b.ue(0);
    let dependent_segments = b.flag(r.percent(40));
    let output_flag = b.flag(r.percent(10));
    let extra_bits = if r.percent(15) { r.below(3) } else { 0 };
    b.u(3, extra_bits);
    b.flag(r.percent(50)); // sign_data_hiding_enabled_flag
    let cabac_init = b.flag(r.percent(50));
    let refs = [r.below(3), r.below(3)];
    b.ue(refs[0]);
    b.ue(refs[1]);
    let init_qp = r.between(-(26 + 6 * (sps.bits_luma as i32 - 8)), 25);
    b.se(init_qp);
    b.flag(r.percent(25)); // constrained_intra_pred_flag
    let transform_skip = b.flag(r.percent(50));
    let depths = sps.log2_ctb - sps.log2_min_cb + 1;
    if b.flag(r.percent(50)) {
        b.ue(r.below(depths)); // diff_cu_qp_delta_depth
    }
    let chroma_qp = [r.between(-12, 12), r.between(-12, 12)];
    b.se(chroma_qp[0]);
    b.se(chroma_qp[1]);
    let slice_chroma_qp = b.flag(sps.chroma_format != 0 && r.percent(40));
    let weighted = b.flag(r.percent(40));
    let weighted_bi = b.flag(r.percent(40));
    b.flag(r.percent(30)); // transquant_bypass_enabled_flag
    let tiles = b.flag(r.percent(45) && sps.columns * sps.rows > 1);
    let wavefronts = b.flag(r.percent(35));
    let (mut tile_columns, mut tile_rows) = (vec![sps.columns], vec![sps.rows]);
    if tiles {
        let uniform = r.percent(40);
        while tile_columns.len() * tile_rows.len() == 1 {
            tile_columns = cut(r, sps.columns, uniform);
            tile_rows = cut(r, sps.rows, uniform);
        }
        b.ue(tile_columns.len() as u32 - 1);
        b.ue(tile_rows.len() as u32 - 1);
        if !b.flag(uniform) {
            for sizes in [&tile_columns, &tile_rows] {
                for size in &sizes[..sizes.len() - 1] {
                    b.ue(size - 1);
                }
            }
        }
        b.flag(r.percent(60)); // loop_filter_across_tiles_enabled_flag
    }
    let filter_across_slices = b.flag(r.percent(60));
    let (mut deblocking_override, mut deblocking_off) = (false, false);
    if b.flag(r.percent(50)) {
        deblocking_override = b.flag(r.percent(50));
        deblocking_off = b.flag(r.percent(30));
        if !deblocking_off {
            b.se(r.between(-6, 6));
            b.se(r.between(-6, 6));
        }
    }
    if b.flag(sps.scaling_lists && r.percent(40)) {
        scaling_lists(&mut b, r);
    }
    let list_modification = b.flag(r.percent(40));
    b.ue(r.below(sps.log2_ctb - 1)); // log2_parallel_merge_level_minus2
    let header_extension = b.flag(r.percent(15));
    let mut chroma_qp_offset_lists = false;
    let range_extensions = sps.range_extensions && r.percent(80);
    let screen = sps.screen.filter(|_| r.percent(90));
    if b.flag(range_extensions || screen.is_some()) {
        b.u(
            8,
            u32::from(range_extensions) << 7 | u32::from(screen.is_some()) << 4,
        );
    }
    if range_extensions {
        if transform_skip {
            b.ue(r.below(4)); // log2_max_transform_skip_block_size_minus2
        }
        b.flag(sps.chroma_format == 3 && r.percent(60)); // cross_component_prediction
        chroma_qp_offset_lists = b.flag(sps.chroma_format != 0 && r.percent(50));
        if chroma_qp_offset_lists {
            b.ue(r.below(depths));
            let last = r.below(6);
            b.ue(last);
            for _ in 0..=last {
                b.se(r.between(-12, 12));
                b.se(r.between(-12, 12));
            }
        }
        for bits in [sps.bits_luma, sps.bits_chroma] {
            b.ue(r.below(bits.saturating_sub(10) + 1)); // log2_sao_offset_scale
        }
    }
    let (mut own_reference, mut transform_qp) = (false, None);
    if let Some(screen) = screen {
        own_reference = b.flag(screen.own_reference && r.percent(80));
        if b.flag(sps.chroma_format == 3 && r.percent(70)) {
            let in_slices = b.flag(r.percent(50));
            let offsets = [0; 3].map(|_| r.between(-12, 12));
            for (offset, plus) in offsets.iter().zip([5, 5, 3]) {
                b.se(offset + plus);
            }
            transform_qp = in_slices.then_some(offsets);
        }
        let predictor = screen.palette.map_or(0, |[_, predictor]| predictor);
        if b.flag(predictor > 0 && r.percent(40)) {
            let entries = r.below(predictor + 1);
            b.ue(entries);
            if entries > 0 {
                let grey = sps.chroma_format == 0;
                b.flag(grey && !sps.apart); // monochrome_palette_flag
                b.ue(sps.bits_luma - 8);
                if !grey || sps.apart {
                    b.ue(sps.bits_chroma - 8);
                }
                let bits = [sps.bits_luma, sps.bits_chroma, sps.bits_chroma];
                palette(&mut b, r, &bits[..if grey { 1 } else { 3 }], entries);
                if sps.apart {
                    unused(&mut b, sps.bits_luma, entries);
                }
            }
        }
    }
    b.end();
    let pps = Pps {
        dependent_segments,
        output_flag,
        extra_bits,
        cabac_init,
        refs,
        init_qp,
        chroma_qp,
        slice_chroma_qp,
        weighted,
        weighted_bi,
        tile_columns,
        tile_rows,
        tiles,
        wavefronts,
        filter_across_slices,
        deblocking_override,
        deblocking_off,
        list_modification,
        header_extension,
        chroma_qp_offset_lists,
        own_reference,
        transform_qp,
    };
    (pps, b.bytes)
}
