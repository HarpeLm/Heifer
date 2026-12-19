//! AV1 encoding of arbitrary pictures and sequences (still 8/10/12-bit, 4:2:0/4:2:2/4:4:4/mono,
//! speed presets, and P/B-frame GOP sequences): must never panic, and the decoder must read every
//! picture back at its size.
#![no_main]
use heifer_av1_enc::encoder::{
    ChromaFormat, EncoderConfig, Planes, SequenceEncoder, SpeedPreset, encode_image,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let [w, h, q, flags, extra, samples @ ..] = data else {
        return;
    };
    let bit_depth = match flags & 3 {
        0 | 1 => 8,
        2 => 10,
        _ => 12,
    };
    let chroma_format = match (flags >> 2) & 3 {
        0 => ChromaFormat::Yuv420,
        1 => ChromaFormat::Yuv422,
        2 => ChromaFormat::Yuv444,
        _ => ChromaFormat::Monochrome,
    };
    let speed = match (flags >> 4) & 3 {
        0 | 1 => SpeedPreset::Fast,
        2 => SpeedPreset::Medium,
        _ => SpeedPreset::Slow,
    };
    let seq_mode = flags & 64 != 0;
    let use_gop = flags & 128 != 0;
    // Sequences at the slow preset search every partition of up to 6 frames: at 36×36 (12-bit
    // 4:4:4, q 1) one run took over 10 s under the sanitizers on CI and was reported as slow.
    let limit = match (seq_mode, speed == SpeedPreset::Slow) {
        (true, true) => 20,
        (true, false) | (false, true) => 36,
        (false, false) => 64,
    };
    let (w, h) = (usize::from(*w % limit) + 1, usize::from(*h % limit) + 1);
    let monochrome = chroma_format == ChromaFormat::Monochrome;
    let (cw, ch) = match chroma_format {
        ChromaFormat::Yuv444 => (w, h),
        ChromaFormat::Yuv422 => (w.div_ceil(2), h),
        ChromaFormat::Yuv420 | ChromaFormat::Monochrome => (w.div_ceil(2), h.div_ceil(2)),
        _ => unreachable!(),
    };
    let max = (1u16 << bit_depth) - 1;
    let make_plane = |n: usize, seed: usize| -> Vec<u16> {
        (0..n)
            .map(|i| {
                let v = samples.get((i + seed) % samples.len().max(1)).copied();
                let v = u16::from(v.unwrap_or(i as u8)) << (bit_depth - 8);
                v.wrapping_add(((i + seed) * 7) as u16 & 3) & max
            })
            .collect()
    };
    let threads = if extra & 1 != 0 && w >= 16 && h >= 16 {
        2
    } else {
        1
    };
    let config = EncoderConfig::default()
        .with_base_q_idx(*q)
        .with_chroma_format(chroma_format)
        .with_speed(speed)
        .with_threads(threads);

    if !seq_mode {
        let (y, u, v) = (
            make_plane(w * h, 0),
            make_plane(cw * ch, 1),
            make_plane(cw * ch, 2),
        );
        let planes = Planes {
            y: &y,
            chroma: (!monochrome).then_some((&u[..], &v[..])),
            bit_depth,
        };
        let image = encode_image(w as u32, h as u32, planes, &config).expect("valid picture");
        let frames = heifer_av1_dec::frames(&image.data, &image.sequence_header).expect("frames");
        let picture = heifer_av1_dec::decode_frame(&frames[0]).expect("decodable");
        assert_eq!((picture.width, picture.height), (w as u32, h as u32));
        assert_eq!(picture.planes.len(), if monochrome { 1 } else { 3 });
        return;
    }

    let num_frames = usize::from(extra % 5) + 2;
    let kf_interval = usize::from((extra >> 3) % 4) + 1;
    let raw: Vec<(Vec<u16>, Vec<u16>, Vec<u16>)> = (0..num_frames)
        .map(|t| {
            let y = make_plane(w * h, t * 3);
            let (u, v) = if monochrome {
                (Vec::new(), Vec::new())
            } else {
                (
                    make_plane(cw * ch, 1 + t * 3),
                    make_plane(cw * ch, 2 + t * 3),
                )
            };
            (y, u, v)
        })
        .collect();
    let frame_planes: Vec<Planes<'_>> = raw
        .iter()
        .map(|(y, u, v)| Planes {
            y,
            chroma: (!monochrome).then_some((&u[..], &v[..])),
            bit_depth,
        })
        .collect();
    let mut seq_enc =
        SequenceEncoder::new(w as u32, h as u32, config).with_keyframe_interval(kf_interval);
    let encoded = if use_gop {
        seq_enc.encode_gop(&frame_planes).expect("valid GOP")
    } else {
        frame_planes
            .iter()
            .map(|&p| seq_enc.encode_frame(p).expect("valid frame"))
            .collect()
    };
    assert_eq!(encoded.len(), num_frames);
    let mut parser =
        heifer_av1_dec::FrameParser::from_config(&encoded[0].sequence_header).expect("parser");
    let mut dec = heifer_av1_dec::Decoder::new().with_max_pixels(u64::MAX);
    for enc in &encoded {
        let parsed = parser.parse(&enc.frame_data).expect("parsed frames");
        let mut shown = None;
        for frame in parsed {
            if let Some(pic) = dec.decode(&frame).expect("decodable frame") {
                shown = Some(pic);
            }
        }
        let pic = shown.expect("shown picture");
        assert_eq!((pic.width, pic.height), (w as u32, h as u32));
        assert_eq!(pic.planes.len(), if monochrome { 1 } else { 3 });
    }
});
