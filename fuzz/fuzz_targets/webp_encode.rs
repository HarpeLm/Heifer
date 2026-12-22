//! WebP encoding of arbitrary pictures and animations: must never panic, and the decoder must give
//! back every pixel of lossless files, and the size and alpha of lossy ones.
#![no_main]
use heifer::DecodeControl;
use heifer_webp_dec::container::WebpFile;
use heifer_webp_dec::{animation, decode_with_threads};
use heifer_webp_enc::{AnimationEncoder, Config, SpeedPreset, encode};
use libfuzzer_sys::fuzz_target;

/// Pixels that are the same to a viewer: the colours of fully transparent ones do not count.
fn visible(rgba: &[u8]) -> Vec<[u8; 4]> {
    let pixels = rgba.as_chunks::<4>().0.iter();
    pixels
        .map(|px| if px[3] == 0 { [0; 4] } else { *px })
        .collect()
}

fn alpha(rgba: &[u8]) -> Vec<u8> {
    rgba.iter().skip(3).step_by(4).copied().collect()
}

fuzz_target!(|data: &[u8]| {
    let [w, h, quality, flags, extra, samples @ ..] = data else {
        return;
    };
    let speed = match flags & 3 {
        0 => SpeedPreset::Fast,
        1 => SpeedPreset::Medium,
        2 => SpeedPreset::Thorough,
        _ => SpeedPreset::Slow,
    };
    let lossless = flags & 4 != 0;
    let animated = flags & 8 != 0;
    let threads = 1 + usize::from(extra & 3);
    let config = Config::default()
        .with_lossless(lossless)
        .with_quality(f32::from(quality % 101))
        .with_speed(speed)
        .with_threads(threads);

    // Any shape up to 256 pixels wide or high, in a bounded area. The slower presets search the
    // alpha plane of a lossy picture once for each filter: 4096 pixels of noise took over 2 s.
    let area = match (animated, flags & 2 != 0) {
        (false, false) => 1 << 12,
        (false, true) | (true, false) => 1 << 11,
        (true, true) => 1 << 9,
    };
    let w = usize::from(*w) + 1;
    let h = usize::from(*h) % (area / w) + 1;

    // Raw pixels, few colours, or a gradient with noise, to reach every transform of VP8L.
    let sample = |i: usize| samples.get(i % samples.len().max(1)).map_or(0, |&v| v);
    let pixel = |x: usize, y: usize, seed: usize| -> [u8; 4] {
        let i = y * w + x + seed;
        let s = sample(i);
        let [r, g, b, a] = match (flags >> 4) & 3 {
            0 | 1 => [0, 1, 2, 3].map(|c| sample(4 * i + c)),
            2 => [s, s.wrapping_mul(5), !s, s.wrapping_mul(85)],
            _ => {
                let v = (x * 3 + y * 2 + seed) as u8;
                [v ^ (s & 7), v.wrapping_add(s >> 5), !v, v | (s & 0xc0)]
            }
        };
        [r, g, b, if flags & 64 != 0 { a } else { 255 }]
    };
    let picture =
        |seed: usize| -> Vec<u8> { (0..w * h).flat_map(|i| pixel(i % w, i / w, seed)).collect() };

    let (width, height) = (w as u32, h as u32);
    if !animated {
        let rgba = picture(0);
        let file = encode(width, height, &rgba, &config).expect("valid picture");
        if threads > 1 {
            let one = encode(width, height, &rgba, &config.with_threads(1));
            assert!(
                one.as_ref() == Ok(&file),
                "{threads} threads change the file"
            );
        }
        let image = decode_with_threads(&file, u64::MAX, 1).expect("decodable");
        assert_eq!((image.width, image.height), (width, height));
        if lossless {
            assert!(image.rgba == rgba, "lossless pixels differ");
        } else {
            assert!(alpha(&image.rgba) == alpha(&rgba), "alpha differs");
        }
        return;
    }

    // Each picture changes a rectangle of the one before, or nothing.
    let mut pictures = vec![picture(0)];
    for t in 1..usize::from(extra >> 2) % 5 + 2 {
        let mut next = pictures[t - 1].clone();
        let corner = |i: usize, size: usize| usize::from(sample(4 * t + i)) % (size + 1);
        for y in corner(0, h)..corner(1, h) {
            for x in corner(2, w)..corner(3, w) {
                next[4 * (y * w + x)..][..4].copy_from_slice(&pixel(x, y, 7 * t));
            }
        }
        pictures.push(next);
    }
    let duration = |t: usize| 10 + t as u32;
    let mut encoder = AnimationEncoder::new(width, height, &config).expect("valid size");
    for (t, rgba) in pictures.iter().enumerate() {
        encoder.push(rgba, duration(t)).expect("valid picture");
    }
    let bytes = encoder.finish().expect("valid animation");
    let file = WebpFile::parse(&bytes).expect("valid file");
    assert_eq!((file.width, file.height), (width, height));
    let mut frames = animation::frames(&file, u64::MAX, 1, &DecodeControl::new())
        .expect("valid size")
        .map(|frame| frame.expect("decodable frame"));
    // Pictures that look the same may share a frame: compare what is shown at the time of each.
    let mut shown = frames.next().expect("a frame");
    let (mut time, mut end) = (0, shown.duration_ms);
    for (t, rgba) in pictures.iter().enumerate() {
        while end <= time {
            shown = frames.next().expect("a frame for each picture");
            end += shown.duration_ms;
        }
        if lossless {
            assert!(visible(&shown.rgba) == visible(rgba), "picture {t} differs");
        } else {
            assert!(alpha(&shown.rgba) == alpha(rgba), "alpha of picture {t}");
        }
        time += duration(t);
    }
    assert_eq!(end, time, "the animation lasts as long as its pictures");
    assert!(frames.next().is_none());
});
