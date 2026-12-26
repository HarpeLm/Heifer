//! Integration tests for VUI timing/HRD metadata, field/`pic_timing` SEI metadata,
//! and MV-HEVC (Annex F/G) multi-view decoding.

use std::process::Command;

use heifer_hevc_dec::cabac::{ContextModel, RANGE_TAB_LPS, TRANS_IDX_LPS};
use heifer_hevc_dec::contexts::{Contexts, ctx};
use heifer_hevc_dec::slice::SliceType;
use heifer_hevc_dec::{
    DecodeOptions, Error, PicStruct, SequenceDecoder, SourceScanType, access_units, decode_picture,
    split_annex_b,
};

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    n: usize,
}

impl BitWriter {
    fn bit(&mut self, b: bool) -> &mut Self {
        if self.n % 8 == 0 {
            self.bytes.push(0);
        }
        if b {
            *self.bytes.last_mut().unwrap() |= 0x80 >> (self.n % 8);
        }
        self.n += 1;
        self
    }

    fn bits(&mut self, v: u32, n: u32) -> &mut Self {
        for i in (0..n).rev() {
            self.bit((v >> i) & 1 == 1);
        }
        self
    }

    fn ue(&mut self, v: u32) -> &mut Self {
        let x = v + 1;
        let len = 32 - x.leading_zeros();
        self.bits(0, len - 1).bits(x, len)
    }

    fn se(&mut self, v: i32) -> &mut Self {
        self.ue(if v > 0 {
            2 * v as u32 - 1
        } else {
            (-2 * v) as u32
        })
    }

    fn is_aligned(&self) -> bool {
        self.n % 8 == 0
    }

    fn byte_align_one(&mut self) -> Vec<u8> {
        self.bit(true);
        while !self.is_aligned() {
            self.bit(false);
        }
        std::mem::take(&mut self.bytes)
    }
}

/// Carry-propagating H.265 §9.3.4.3 arithmetic encoder (matches `ArithmeticDecoder` & `ffmpeg`).
struct ExactCabac {
    low: u32,
    range: u32,
    bits: Vec<u8>,
}

impl ExactCabac {
    fn new() -> Self {
        Self {
            low: 0,
            range: 510,
            bits: Vec::new(),
        }
    }

    fn push_bit_with_carry(&mut self, val: u32) {
        if val >= 2 {
            let mut i = self.bits.len();
            while i > 0 {
                i -= 1;
                if self.bits[i] == 0 {
                    self.bits[i] = 1;
                    break;
                }
                self.bits[i] = 0;
            }
            self.bits.push((val & 1) as u8);
        } else {
            self.bits.push(val as u8);
        }
    }

    fn renorm(&mut self) {
        while self.range < 256 {
            self.push_bit_with_carry(self.low >> 8);
            self.low = (self.low & 0xFF) << 1;
            self.range <<= 1;
        }
    }

    fn bin(&mut self, ctx: &mut ContextModel, val: u8) {
        let q = ((self.range >> 6) & 3) as usize;
        let lps = u32::from(RANGE_TAB_LPS[ctx.state as usize][q]);
        self.range -= lps;
        if val != ctx.mps {
            self.low += self.range;
            self.range = lps;
            if ctx.state == 0 {
                ctx.mps ^= 1;
            }
            ctx.state = TRANS_IDX_LPS[ctx.state as usize];
        } else if ctx.state < 62 {
            ctx.state += 1;
        }
        self.renorm();
    }

    fn terminate(&mut self, val: u8) {
        self.range -= 2;
        if val != 0 {
            self.low += self.range;
            self.range = 2;
        }
        self.renorm();
    }

    fn finish(mut self) -> Vec<u8> {
        let carry = self.low >> 9;
        if carry != 0 {
            let mut i = self.bits.len();
            while i > 0 {
                i -= 1;
                if self.bits[i] == 0 {
                    self.bits[i] = 1;
                    break;
                }
                self.bits[i] = 0;
            }
        }
        for shift in (0..9).rev() {
            self.bits.push(((self.low >> shift) & 1) as u8);
        }
        let mut out = vec![0u8; self.bits.len().div_ceil(8)];
        for (i, &b) in self.bits.iter().enumerate() {
            if b != 0 {
                out[i / 8] |= 0x80 >> (i % 8);
            }
        }
        out
    }
}

/// Inserts emulation prevention bytes and wraps an RBSP in an Annex B start code.
fn annex_b_nal(nal_type: u8, layer_id: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = vec![
        0,
        0,
        0,
        1,
        (nal_type << 1) | (layer_id >> 5),
        ((layer_id & 0x1F) << 3) | 1,
    ];
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

fn ptl(w: &mut BitWriter) {
    w.bits(0, 2).bit(false).bits(1, 5).bits(0x6000_0000, 32);
    w.bits(0, 32).bits(0, 16).bits(93, 8);
}

fn build_mv_hevc_vps(width: u32, height: u32) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.bits(0, 4); // vps_id = 0
    w.bit(true).bit(true); // base_layer_internal, base_layer_available
    w.bits(1, 6); // vps_max_layers_minus1 = 1 (2 layers)
    w.bits(0, 3); // vps_max_sub_layers_minus1 = 0
    w.bit(true); // vps_temporal_id_nesting_flag
    w.bits(0xFFFF, 16);
    ptl(&mut w);
    w.bit(true).ue(1).ue(0).ue(0); // ordering: dpb=2, reorder=0, latency=0
    w.bits(1, 6); // vps_max_layer_id = 1
    w.ue(1); // vps_num_layer_sets_minus1 = 1
    w.bit(true).bit(true); // layer_id_included_flag[1][0..=1]
    w.bit(true).bits(1, 32).bits(30, 32).bit(false).ue(0); // timing: 30 fps
    w.bit(true); // vps_extension_flag = 1
    while !w.is_aligned() {
        w.bit(true);
    }
    w.bits(93, 8); // ptl(0, 0)
    w.bit(false); // splitting_flag = 0
    for sm in 0..16 {
        w.bit(sm == 1); // view order index
    }
    w.bits(0, 3); // dimension_id_len_minus1[0] = 0 (1 bit)
    w.bit(false); // vps_nuh_layer_id_present_flag = 0 -> layer_id_in_nuh[1] = 1
    w.bits(1, 1); // ViewOrderIdx[1] = 1
    w.bits(2, 4).bits(0, 2).bits(1, 2); // view_id_len = 2, view_ids = [0, 1]
    w.bit(true); // direct_dependency_flag[1][0] = 1
    w.bit(false).bit(false).bit(false); // sub_layers, max_tid_ref, default_ref_layers_active
    w.ue(1); // vps_num_profile_tier_level_minus1 = 1
    w.ue(0).bits(0, 2); // num_add_olss = 0, default_output_layer_idc = 0
    w.bits(0, 1).bits(1, 1); // ptl_idx for OLS 1 layers 0 and 1
    w.ue(0); // vps_num_rep_formats_minus1 = 0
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
    w.byte_align_one()
}

fn build_sps_16x16_pcm(with_field_vui: bool) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.bits(0, 4).bits(0, 3).bit(true); // vps 0, sub_layers 0, nesting
    ptl(&mut w);
    w.ue(0).ue(1).ue(16).ue(16).bit(false); // sps 0, 4:2:0, 16x16, no crop
    w.ue(0).ue(0).ue(4); // 8-bit, log2_max_poc_lsb = 8
    w.bit(true).ue(1).ue(0).ue(0); // dpb=2, reorder=0, latency=0
    // CB 16..16 (min=4, diff=0), TB 4..8 (min=2, diff=1)
    w.ue(1).ue(0).ue(0).ue(1).ue(0).ue(0);
    w.bit(false).bit(false).bit(false); // scaling, amp, sao
    // pcm_enabled = 1: 8-bit, log2_min=4, diff=0, loop_filter_disabled=1
    w.bit(true).bits(7, 4).bits(7, 4).ue(1).ue(0).bit(true);
    w.ue(0).bit(false).bit(false).bit(false); // 0 st_rps, lt, tmvp, strong_smoothing
    if with_field_vui {
        w.bit(true);
        w.bit(false).bit(false).bit(false).bit(false); // ar, overscan, video_sig, chroma_loc
        w.bit(false).bit(true).bit(true); // neutral=0, field_seq=1, frame_field_info=1
        w.bit(false); // default_display_window
        w.bit(true).bits(1001, 32).bits(60000, 32).bit(true).ue(0); // timing 60000/1001
        w.bit(true); // hrd_parameters present
        w.bit(true).bit(false).bit(false); // nal_hrd=1, vcl=0, sub_pic=0
        w.bits(0, 4).bits(0, 4); // scales
        w.bits(23, 5).bits(23, 5).bits(23, 5); // delay lengths
        w.bit(true).ue(0).ue(0); // fixed_pic_rate, elemental_duration, cpb_cnt_minus1
        w.ue(10).ue(20).bit(true); // bit_rate, cpb_size, cbr
        w.bit(false); // bitstream_restriction
    } else {
        w.bit(false);
    }
    w.bit(false); // sps_extension_present_flag
    w.byte_align_one()
}

fn build_multilayer_sps_16x16_pcm() -> Vec<u8> {
    let mut w = BitWriter::default();
    w.bits(0, 4).bits(7, 3); // vps 0, MultiLayerExtSpsFlag = 1
    w.ue(1); // sps_id = 1
    w.bit(false); // update_rep_format_flag = 0 (inherits 16x16 4:2:0 8-bit)
    w.ue(4); // log2_max_poc_lsb = 8
    // CB 16..16, TB 4..8
    w.ue(1).ue(0).ue(0).ue(1).ue(0).ue(0);
    w.bit(false).bit(false).bit(false); // scaling, amp, sao
    w.bit(true).bits(7, 4).bits(7, 4).ue(1).ue(0).bit(true); // pcm
    w.ue(0).bit(false).bit(false).bit(false); // st_rps=0, lt, tmvp, strong_smoothing
    w.bit(false); // vui = 0
    w.bit(true).bit(false).bit(true).bits(0, 6); // sps_ext, range=0, multilayer=1
    w.bit(false); // inter_view_mv_vert_constraint_flag = 0
    w.byte_align_one()
}

fn build_pps(pps_id: u32, sps_id: u32) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.ue(pps_id).ue(sps_id);
    w.bit(false).bit(false).bits(0, 3).bit(false).bit(false);
    w.ue(0).ue(0).se(0).bit(false).bit(false).bit(false);
    w.se(0).se(0).bit(false).bit(false).bit(false).bit(false);
    w.bit(false).bit(false).bit(false); // tiles, wpp, loop_filter_across_slices
    // deblocking_filter_control_present=1, override=0, disabled=1
    w.bit(true).bit(false).bit(true);
    w.bit(false).bit(false).ue(0).bit(false).bit(false);
    w.byte_align_one()
}

fn build_pcm_layer0_idr_rbsp(y: &[u8], cb: &[u8], cr: &[u8], qp: i32) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.bit(true).bit(false).ue(0).ue(2); // first, no_output, pps=0, I slice
    pcm_slice(w, y, cb, cr, qp)
}

/// An I slice of layer 0, or a P slice of layer 1 predicted from it, in a picture that is not an
/// IDR one and refers to no other picture.
fn build_later_rbsp(layer: u32, irap: bool, poc_lsb: u32) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.bit(true); // first
    if irap {
        w.bit(false); // no_output
    }
    w.ue(layer).ue(2 - layer).bits(poc_lsb, 8); // pps, slice type, slice_pic_order_cnt_lsb
    w.bit(false).ue(0).ue(0); // no short-term reference picture
    if layer == 0 {
        let (y, cb, cr) = sample_yuv_pattern(60);
        pcm_slice(w, &y, &cb, &cr, 26)
    } else {
        skipped_slice(w, 26)
    }
}

fn pcm_slice(mut w: BitWriter, y: &[u8], cb: &[u8], cr: &[u8], qp: i32) -> Vec<u8> {
    w.se(qp - 26);
    let mut rbsp = w.byte_align_one();

    let mut contexts = Contexts::new_with_type(qp, Contexts::init_type(SliceType::I, false));
    let mut cab = ExactCabac::new();
    cab.bin(&mut contexts[ctx::PART_MODE], 1); // PART_2Nx2N
    cab.terminate(1); // pcm_flag = 1
    rbsp.extend_from_slice(&cab.finish());
    rbsp.extend_from_slice(y);
    rbsp.extend_from_slice(cb);
    rbsp.extend_from_slice(cr);

    let mut end = ExactCabac::new();
    end.terminate(1); // end_of_slice_segment_flag = 1
    rbsp.extend_from_slice(&end.finish());
    rbsp
}

fn build_pskip_layer1_idr_rbsp(pps_id: u32, poc_lsb: u32, qp: i32) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.bit(true).bit(false).ue(pps_id).ue(1); // first, no_output, pps, P slice
    w.bits(poc_lsb, 8); // slice_pic_order_cnt_lsb (present on layer 1 even for IDR!)
    skipped_slice(w, qp)
}

fn skipped_slice(mut w: BitWriter, qp: i32) -> Vec<u8> {
    w.bit(true); // inter_layer_pred_enabled_flag = 1 (direct ref layer = [0])
    w.bit(false); // num_ref_idx_active_override_flag = 0 (l0 active = 1)
    w.ue(4); // five_minus_max_num_merge_cand = 4 -> max_num_merge_cand = 1
    w.se(qp - 26);
    let mut rbsp = w.byte_align_one();

    let mut contexts = Contexts::new_with_type(qp, Contexts::init_type(SliceType::P, false));
    let mut cab = ExactCabac::new();
    cab.bin(&mut contexts[ctx::CU_SKIP_FLAG], 1); // cu_skip_flag = 1 (merge_idx=0 inferred)
    cab.terminate(1); // end_of_slice_segment_flag = 1
    rbsp.extend_from_slice(&cab.finish());
    rbsp
}

fn sample_yuv_pattern(offset: u8) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut y = Vec::with_capacity(256);
    for r in 0..16u8 {
        for c in 0..16u8 {
            y.push(offset.wrapping_add(r * 8).wrapping_add(c * 4));
        }
    }
    let mut cb = Vec::with_capacity(64);
    let mut cr = Vec::with_capacity(64);
    for r in 0..8u8 {
        for c in 0..8u8 {
            cb.push(96u8.wrapping_add(offset / 4).wrapping_add(r * 4 + c * 2));
            cr.push(140u8.wrapping_sub(offset / 4).wrapping_sub(r * 3) + c * 2);
        }
    }
    (y, cb, cr)
}

#[test]
fn vui_timing_hrd_and_pic_timing_sei_metadata() {
    let (y, cb, cr) = sample_yuv_pattern(40);
    let sps = build_sps_16x16_pcm(true);
    let pps = build_pps(0, 0);
    let idr = build_pcm_layer0_idr_rbsp(&y, &cb, &cr, 26);

    // Prefix SEI: pic_timing (payload_type=1, size=1): TopField, Interlaced, dup=0.
    let sei_top = [1u8, 1, 1 << 4, 0x80];
    let mut stream = Vec::new();
    stream.extend_from_slice(&annex_b_nal(33, 0, &sps));
    stream.extend_from_slice(&annex_b_nal(34, 0, &pps));
    stream.extend_from_slice(&annex_b_nal(39, 0, &sei_top));
    stream.extend_from_slice(&annex_b_nal(19, 0, &idr));

    let mut dec = SequenceDecoder::new(DecodeOptions::new());
    let frame = dec.decode(&stream).unwrap();
    assert_eq!(frame.widths[0], 16);
    assert_eq!(frame.heights[0], 16);
    assert_eq!(
        frame.planes[0],
        y.iter().map(|&v| u16::from(v)).collect::<Vec<_>>()
    );
    assert_eq!(
        frame.planes[1],
        cb.iter().map(|&v| u16::from(v)).collect::<Vec<_>>()
    );
    assert_eq!(
        frame.planes[2],
        cr.iter().map(|&v| u16::from(v)).collect::<Vec<_>>()
    );
    assert_eq!(dec.timing_info().unwrap().frame_rate(), Some((60000, 1001)));
    let hrd = dec.hrd_parameters().unwrap();
    assert!(hrd.nal_hrd_parameters_present_flag);
    assert!(!hrd.vcl_hrd_parameters_present_flag);
    assert!(dec.field_seq());
    assert!(dec.frame_field_info_present());
    let pt = dec.last_pic_timing().unwrap();
    assert_eq!(pt.pic_struct, PicStruct::TopField);
    assert!(pt.pic_struct.is_field());
    assert_eq!(pt.source_scan_type, SourceScanType::Interlaced);
    assert!(!pt.duplicate_flag);

    let mut layers = SequenceDecoder::new(DecodeOptions::new());
    layers.decode_layers(&stream).unwrap();
    assert_eq!(layers.last_pic_timing(), Some(pt));
}

/// The second view has its own state: it goes on after its random access point, whose leading
/// pictures are skipped (§8.1.3).
#[test]
fn both_views_go_on_after_a_random_access_point() {
    let stream = build_mv_hevc_stream(&[sample_yuv_pattern(40)]);
    let sets = split_annex_b(&stream).filter(|nal| nal[0] >> 1 >= 32);
    let sets: Vec<u8> = sets
        .flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat())
        .collect();
    let picture = |unit_type: u8, poc: u32| {
        let slice = |layer: u8| {
            let rbsp = build_later_rbsp(layer.into(), unit_type >= 16, poc);
            annex_b_nal(unit_type, layer, &rbsp)
        };
        [slice(0), slice(1)].concat()
    };
    let mut decoder = SequenceDecoder::new(DecodeOptions::new());
    let first = decoder
        .decode_layers(&[sets, picture(21, 5)].concat())
        .unwrap();
    assert_eq!(first.len(), 2);
    for leading in [8, 9] {
        let views = decoder.decode_layers(&picture(leading, 3)).unwrap();
        assert_eq!(views, []);
    }
    let views = decoder.decode_layers(&picture(1, 6)).unwrap();
    let pocs: Vec<_> = views.iter().map(|view| (view.layer_id, view.poc)).collect();
    assert_eq!(pocs, [(0, 6), (1, 6)]);
    assert_eq!(views[0].frame.planes, views[1].frame.planes);
}

fn build_mv_hevc_stream(frames: &[(Vec<u8>, Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let vps = build_mv_hevc_vps(16, 16);
    let sps0 = build_sps_16x16_pcm(false);
    let pps0 = build_pps(0, 0);
    let sps1 = build_multilayer_sps_16x16_pcm();
    let pps1 = build_pps(1, 1);

    let mut stream = Vec::new();
    for (idx, (y, cb, cr)) in frames.iter().enumerate() {
        let idr0 = build_pcm_layer0_idr_rbsp(y, cb, cr, 26);
        let p1 = build_pskip_layer1_idr_rbsp(1, 0, 26);
        if idx == 0 {
            stream.extend_from_slice(&annex_b_nal(32, 0, &vps));
            stream.extend_from_slice(&annex_b_nal(33, 0, &sps0));
            stream.extend_from_slice(&annex_b_nal(34, 0, &pps0));
        }
        stream.extend_from_slice(&annex_b_nal(19, 0, &idr0));
        if idx == 0 {
            stream.extend_from_slice(&annex_b_nal(33, 1, &sps1));
            stream.extend_from_slice(&annex_b_nal(34, 1, &pps1));
        }
        stream.extend_from_slice(&annex_b_nal(19, 1, &p1));
    }
    stream
}

fn has_ffmpeg() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ffmpeg_decode_view(stream: &[u8], view_id: u32) -> Vec<u8> {
    let dir = std::env::temp_dir().join(format!("heifer-mv-hevc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let inp = dir.join("in.h265");
    let out = dir.join(format!("view{view_id}.yuv"));
    std::fs::write(&inp, stream).unwrap();
    let output = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-view_ids",
            &view_id.to_string(),
            "-f",
            "hevc",
            "-i",
        ])
        .arg(&inp)
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p"])
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "ffmpeg -view_ids {view_id} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read(&out).unwrap()
}

#[test]
fn mv_hevc_two_views_decode_and_match_ffmpeg() {
    let f0 = sample_yuv_pattern(40);
    let f1 = sample_yuv_pattern(80);
    let frames = vec![f0.clone(), f1.clone()];
    let stream = build_mv_hevc_stream(&frames);
    let aus = access_units(&stream);
    assert_eq!(aus.len(), 2);

    let mut dec = SequenceDecoder::new(DecodeOptions::new());
    let mut all_views = Vec::with_capacity(2);
    for (i, au) in aus.iter().enumerate() {
        let views = dec.decode_layers(au).unwrap();
        assert_eq!(views.len(), 2);
        assert_eq!(dec.view_ids(), vec![(0, 0), (1, 1)]);
        assert_eq!((views[0].layer_id, views[0].view_id), (0, 0));
        assert_eq!((views[1].layer_id, views[1].view_id), (1, 1));
        assert_eq!(views[0].frame.planes, views[1].frame.planes);

        let (y, cb, cr) = &frames[i];
        let expected_y: Vec<u16> = y.iter().map(|&v| u16::from(v)).collect();
        let expected_cb: Vec<u16> = cb.iter().map(|&v| u16::from(v)).collect();
        let expected_cr: Vec<u16> = cr.iter().map(|&v| u16::from(v)).collect();
        assert_eq!(views[0].frame.planes[0], expected_y);
        assert_eq!(views[0].frame.planes[1], expected_cb);
        assert_eq!(views[0].frame.planes[2], expected_cr);
        all_views.push(views);
    }

    // Base-view fallback via single-layer `decode()` returns view 0 identically.
    let mut base_dec = SequenceDecoder::new(DecodeOptions::new());
    for (i, au) in aus.iter().enumerate() {
        let base = base_dec.decode(au).unwrap();
        assert_eq!(base.planes, all_views[i][0].frame.planes);
    }

    // Display-order multi-layer API yields the same two views for both AUs.
    let mut ord_dec = SequenceDecoder::new(DecodeOptions::new());
    let mut got = Vec::new();
    for au in &aus {
        got.extend(ord_dec.decode_layers_in_display_order(au).unwrap());
    }
    got.extend(ord_dec.flush_layers());
    assert_eq!(got.len(), 2);
    for i in 0..2 {
        assert_eq!(got[i].len(), 2);
        assert_eq!(got[i][1].frame.planes, all_views[i][1].frame.planes);
    }

    // Cross-check bit-exactness against ffmpeg when installed.
    if has_ffmpeg() {
        for view_id in [0u32, 1u32] {
            let ff = ffmpeg_decode_view(&stream, view_id);
            assert_eq!(ff.len(), 768, "expected 2 × 384 bytes for view {view_id}");
            let mut ours = Vec::with_capacity(ff.len());
            for views in &all_views {
                for p in &views[view_id as usize].frame.planes {
                    ours.extend(p.iter().map(|&s| s as u8));
                }
            }
            assert_eq!(ours, ff, "MV-HEVC view {view_id} differs from ffmpeg");
        }
    }
}

#[test]
fn the_base_layer_decodes_without_the_other_layers() {
    let (y, cb, cr) = sample_yuv_pattern(40);
    let vps = build_mv_hevc_vps(16, 16);
    let stream = |vps: &[u8], extra: &[u8]| {
        let mut s = annex_b_nal(32, 0, vps);
        s.extend(annex_b_nal(33, 0, &build_sps_16x16_pcm(false)));
        s.extend(annex_b_nal(34, 0, &build_pps(0, 0)));
        s.extend_from_slice(extra);
        s.extend(annex_b_nal(
            19,
            0,
            &build_pcm_layer0_idr_rbsp(&y, &cb, &cr, 26),
        ));
        s
    };
    let decoded = |s: &[u8]| {
        let still = decode_picture(s, DecodeOptions::new()).unwrap();
        let mut sequence = SequenceDecoder::new(DecodeOptions::new());
        assert_eq!(sequence.decode(s).unwrap().planes, still.planes);
        still.planes
    };
    let expected = decoded(&stream(&vps, &[]));
    let luma: Vec<u16> = y.iter().map(|&v| u16::from(v)).collect();
    assert_eq!(expected[0], luma);

    // A VPS cut short, a reserved NAL unit whose temporal ID is not valid, and a layer 1 whose
    // SPS reuses ID 0 with other content.
    let cut = &vps[..vps.len() / 3];
    let reserved = [0, 0, 1, 63 << 1, 0, 0x80];
    let layer1 = [
        annex_b_nal(33, 1, &[0xFF; 4]),
        annex_b_nal(34, 1, &build_pps(0, 0)),
    ]
    .concat();
    assert_eq!(decoded(&stream(cut, &[])), expected);
    assert_eq!(decoded(&stream(&vps, &reserved)), expected);
    assert_eq!(decoded(&stream(&vps, &layer1)), expected);

    // The other layers do need the VPS.
    let mut two_layers = stream(cut, &annex_b_nal(33, 1, &build_multilayer_sps_16x16_pcm()));
    two_layers.extend(annex_b_nal(34, 1, &build_pps(1, 1)));
    two_layers.extend(annex_b_nal(19, 1, &build_pskip_layer1_idr_rbsp(1, 0, 26)));
    let mut dec = SequenceDecoder::new(DecodeOptions::new());
    assert!(dec.decode_layers(&two_layers).is_err());
}

#[test]
fn shvc_spatial_mismatch_is_unimplemented() {
    let (y, cb, cr) = sample_yuv_pattern(40);
    let vps = build_mv_hevc_vps(16, 16);
    let sps0 = build_sps_16x16_pcm(false);
    let pps0 = build_pps(0, 0);
    // Layer 1 SPS explicitly claims another size, bit depth or chroma format than layer 0.
    for (chroma, width, height, depth) in [
        (1, 32, 32, 8),
        (1, 32, 16, 8),
        (1, 16, 32, 8),
        (1, 16, 16, 9),
        (0, 16, 16, 8),
    ] {
        let mut w = BitWriter::default();
        w.bits(0, 4).bits(0, 3).bit(true);
        ptl(&mut w);
        w.ue(1).ue(chroma).ue(width).ue(height).bit(false);
        w.ue(depth - 8).ue(depth - 8).ue(4);
        w.bit(true).ue(1).ue(0).ue(0);
        w.ue(1).ue(0).ue(0).ue(1).ue(0).ue(0);
        w.bit(false).bit(false).bit(false).bit(false);
        w.ue(0).bit(false).bit(false).bit(false);
        w.bit(false).bit(false);
        let sps1 = w.byte_align_one();
        let pps1 = build_pps(1, 1);
        let idr0 = build_pcm_layer0_idr_rbsp(&y, &cb, &cr, 26);
        let p1 = build_pskip_layer1_idr_rbsp(1, 0, 26);

        let mut stream = Vec::new();
        stream.extend_from_slice(&annex_b_nal(32, 0, &vps));
        stream.extend_from_slice(&annex_b_nal(33, 0, &sps0));
        stream.extend_from_slice(&annex_b_nal(34, 0, &pps0));
        stream.extend_from_slice(&annex_b_nal(19, 0, &idr0));
        stream.extend_from_slice(&annex_b_nal(33, 1, &sps1));
        stream.extend_from_slice(&annex_b_nal(34, 1, &pps1));
        stream.extend_from_slice(&annex_b_nal(19, 1, &p1));

        let mut dec = SequenceDecoder::new(DecodeOptions::new());
        let err = dec.decode_layers(&stream).unwrap_err();
        assert!(matches!(err, Error::Unimplemented(_)), "got {err:?}");
    }
}
