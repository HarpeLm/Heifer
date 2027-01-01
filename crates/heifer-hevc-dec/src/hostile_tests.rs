//! Streams of many slices or layers in a few bytes.
use crate::contexts::{Contexts, ctx};
use crate::decoder::{DecodeOptions, DecodeWorkspace, decode_units_view_into};
use crate::testutil::{BitWriter, CabacWriter};
use crate::{Error, SequenceDecoder};

fn ptl(w: &mut BitWriter) {
    w.bits(0, 2).bit(false).bits(4, 5).bits(0, 32);
    w.bits(0, 32).bits(0, 16).bits(93, 8);
}

fn nal(t: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut s = vec![t << 1, 1];
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            s.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        s.push(b);
    }
    s
}

/// A grey picture of `n`×`n` CTBs of 16×16, with `entries` entry points in the first
/// slice segment.
fn picture(n: u32, entries: u32, dependent: bool) -> Vec<Vec<u8>> {
    let mut w = BitWriter::default();
    w.bits(0, 4).bits(0, 3).bit(true);
    ptl(&mut w);
    w.ue(0)
        .ue(0)
        .ue(16 * n)
        .ue(16 * n)
        .bit(false)
        .ue(0)
        .ue(0)
        .ue(4);
    w.bit(true).ue(0).ue(0).ue(0);
    w.ue(1).ue(0).ue(0).ue(2).ue(0).ue(0); // CB 16, TB 4 to 16
    w.bit(false)
        .bit(false)
        .bit(false)
        .bit(false)
        .ue(0)
        .bit(false)
        .bit(false)
        .bit(false);
    w.bit(false).bit(false);
    let sps = w.finish();
    w.ue(0)
        .ue(0)
        .bit(true)
        .bit(false)
        .bits(0, 3)
        .bit(false)
        .bit(false);
    w.ue(0)
        .ue(0)
        .se(0)
        .bit(false)
        .bit(false)
        .bit(false)
        .se(0)
        .se(0);
    w.bit(false)
        .bit(false)
        .bit(false)
        .bit(false)
        .bit(true)
        .bit(false);
    w.ue(n - 1).ue(n - 1).bit(true).bit(false); // tiles
    w.bit(false).bit(true).bit(false).bit(true); // no filter
    w.bit(false).bit(false).ue(0).bit(false).bit(false);
    let pps = w.finish();
    let mut c = Contexts::new(26);
    let mut e = CabacWriter::new();
    e.bin(&mut c[ctx::PART_MODE], true);
    e.bin(&mut c[ctx::PREV_INTRA_LUMA_PRED_FLAG], true);
    e.bypass(0, 1);
    e.bin(&mut c[ctx::CBF_LUMA + 1], false);
    let data = e.stop(&[]);
    let bits = 32 - (n * n - 1).leading_zeros();
    let mut units = vec![nal(33, &sps), nal(34, &pps)];
    for ctb in 0..n * n {
        w.bit(ctb == 0).bit(false).ue(0);
        if ctb > 0 {
            w.bit(dependent).bits(ctb, bits);
        }
        if ctb == 0 || !dependent {
            w.ue(2).se(0);
        }
        if ctb == 0 && entries > 0 {
            w.ue(entries).ue(0);
            for _ in 0..entries {
                w.bit(false);
            }
        } else {
            w.ue(0);
        }
        let mut slice = w.finish();
        slice.extend_from_slice(&data);
        units.push(nal(19, &slice));
    }
    units
}

#[test]
fn a_slice_segment_per_block() {
    let decode = |n, entries, dependent| {
        let units = picture(n, entries, dependent);
        let units = units.iter().map(Vec::as_slice);
        let mut workspace = DecodeWorkspace::default();
        let view = decode_units_view_into(units, DecodeOptions::new(), &mut workspace);
        view.map(|(view, _)| view.width())
    };
    assert_eq!(decode(8, 63, true), Ok(128));
    assert_eq!(decode(8, 0, false), Ok(128));
    // The filters count slices on 16 bits.
    assert_eq!(decode(256, 0, false), Ok(4096));
    let error = Error::Unimplemented("more than 65536 slices in a picture");
    assert_eq!(decode(257, 0, false), Err(error));
}

fn vps_alpha() -> Vec<u8> {
    let mut w = BitWriter::default();
    w.bits(0, 4)
        .bit(true)
        .bit(true)
        .bits(1, 6)
        .bits(0, 3)
        .bit(true)
        .bits(0xffff, 16);
    ptl(&mut w);
    w.bit(true)
        .ue(1)
        .ue(0)
        .ue(0)
        .bits(1, 6)
        .ue(1)
        .bit(true)
        .bit(true);
    w.bit(false).bit(true);
    while !w.is_aligned() {
        w.bit(true);
    }
    w.bits(93, 8).bit(false);
    for sm in 0..16 {
        w.bit(sm == 3); // AuxId
    }
    w.bits(0, 3).bit(false).bits(1, 1).bits(0, 4).bit(true);
    w.bit(false)
        .bit(false)
        .bit(false)
        .ue(1)
        .ue(0)
        .bits(0, 2)
        .bits(0, 1)
        .bits(1, 1)
        .ue(0);
    w.bits(64, 16).bits(64, 16);
    w.bit(true).bits(1, 2).bits(0, 4).bits(0, 4);
    w.bit(false).bit(false).bit(true).bit(false);
    w.finish()
}

/// Parameter sets, and the slice of a grey picture of `side`x`side` in each of `layers`.
fn layered(side: u32, layers: &[u8]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut w = BitWriter::default();
    w.bits(0, 4).bits(0, 3).bit(true);
    ptl(&mut w);
    w.ue(0).ue(0).ue(side).ue(side).bit(false).ue(0).ue(0).ue(0);
    w.bit(true).ue(0).ue(0).ue(0);
    w.ue(2).ue(0).ue(0).ue(3).ue(0).ue(0); // CB 32, TB 4 to 32
    w.bit(false)
        .bit(false)
        .bit(false)
        .bit(false)
        .ue(0)
        .bit(false)
        .bit(false)
        .bit(false);
    w.bit(false).bit(false);
    let sps = w.finish();
    w.ue(0)
        .ue(0)
        .bit(false)
        .bit(false)
        .bits(0, 3)
        .bit(false)
        .bit(false);
    w.ue(0)
        .ue(0)
        .se(0)
        .bit(false)
        .bit(false)
        .bit(false)
        .se(0)
        .se(0);
    w.bit(false)
        .bit(false)
        .bit(false)
        .bit(false)
        .bit(false)
        .bit(false);
    w.bit(false).bit(true).bit(false).bit(true);
    w.bit(false).bit(false).ue(0).bit(false).bit(false);
    let pps = w.finish();
    let mut c = Contexts::new(26);
    let mut e = CabacWriter::new();
    let ctbs = (side / 32).pow(2);
    for ctb in 0..ctbs {
        e.bin(&mut c[ctx::PART_MODE], true);
        e.bin(&mut c[ctx::PREV_INTRA_LUMA_PRED_FLAG], true);
        e.bypass(0, 1);
        e.bin(&mut c[ctx::CBF_LUMA + 1], false);
        if ctb + 1 < ctbs {
            e.go_on();
        }
    }
    let data = e.stop(&[]);
    let slices = layers.iter().map(|&layer| {
        w.bit(true).bit(false).ue(0).ue(2);
        if layer > 0 {
            w.bits(0, 4); // slice_pic_order_cnt_lsb
        }
        w.se(0);
        let mut slice = w.finish();
        slice.extend_from_slice(&data);
        let mut unit = nal(19, &slice);
        unit[0] |= layer >> 5;
        unit[1] = (layer & 31) << 3 | 1;
        unit
    });
    let slices = slices.collect();
    (
        vec![nal(32, &vps_alpha()), nal(33, &sps), nal(34, &pps)],
        slices,
    )
}

#[test]
fn only_the_layers_asked_for_cost_something() {
    let annex_b = |units: &[Vec<u8>]| {
        let units = units.iter().flat_map(|unit| [&[0, 0, 1], &unit[..]]);
        units.flatten().copied().collect::<Vec<u8>>()
    };
    // The alpha layer itself is missing.
    let layers: Vec<u8> = [0].into_iter().chain(2..=62).collect();
    let (sets, slices) = layered(64, &layers);
    let mut decoder = SequenceDecoder::new(DecodeOptions::new().with_max_pixels(64 * 64));
    decoder.add_parameter_sets(&annex_b(&sets)).unwrap();
    assert_eq!(decoder.alpha_layer(), Some(1));
    let stream = annex_b(&slices);
    let layers = decoder.decode_chosen_layers(&stream, &[0, 1]).unwrap();
    assert_eq!((layers.len(), layers[0].layer_id), (1, 0));
    // All of them are more than four pictures of the largest size.
    assert!(matches!(
        decoder.decode_layers(&stream),
        Err(Error::Unimplemented(_))
    ));
}
