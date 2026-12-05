//! AV1 encoding of arbitrary pictures: must never panic, and the decoder must read every
//! picture back at its size.
#![no_main]
use heifer_av1_enc::encoder::{ChromaFormat, EncoderConfig, Planes, encode_image};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let [w, h, q, flags, samples @ ..] = data else {
        return;
    };
    let (w, h) = (usize::from(w % 80) + 1, usize::from(h % 80) + 1);
    let bit_depth = if flags & 1 == 0 { 8 } else { 10 };
    let monochrome = flags & 2 != 0;
    let max = (1u16 << bit_depth) - 1;
    // The samples repeat the input bytes; past them, a ramp.
    let plane = |n: usize, seed: usize| -> Vec<u16> {
        (0..n)
            .map(|i| {
                let v = samples.get((i + seed) % samples.len().max(1)).copied();
                let v = u16::from(v.unwrap_or(i as u8)) << (bit_depth - 8);
                v.wrapping_add((i * 7) as u16 & 3) & max
            })
            .collect()
    };
    let yuv444 = !monochrome && flags & 4 != 0;
    let (cw, ch) = if yuv444 {
        (w, h)
    } else {
        (w.div_ceil(2), h.div_ceil(2))
    };
    let (y, u, v) = (plane(w * h, 0), plane(cw * ch, 1), plane(cw * ch, 2));
    let planes = Planes {
        y: &y,
        chroma: (!monochrome).then_some((&u[..], &v[..])),
        bit_depth,
    };
    let config = EncoderConfig::default()
        .with_base_q_idx(*q)
        .with_chroma_format(if monochrome {
            ChromaFormat::Monochrome
        } else if yuv444 {
            ChromaFormat::Yuv444
        } else {
            ChromaFormat::Yuv420
        });
    let image = encode_image(w as u32, h as u32, planes, &config).expect("valid picture");
    let frames = heifer_av1_dec::frames(&image.data, &image.sequence_header).expect("frames");
    let picture = heifer_av1_dec::decode_frame(&frames[0]).expect("decodable");
    assert_eq!((picture.width, picture.height), (w as u32, h as u32));
    assert_eq!(picture.planes.len(), if monochrome { 1 } else { 3 });
});
