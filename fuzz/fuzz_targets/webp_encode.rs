//! WebP encoding of arbitrary pictures and animations, by the codec crate or through `heifer` with
//! metadata: must never panic, and the decoder must give back every pixel of lossless files, near
//! ones of near-lossless files, and the size and alpha of lossy ones.
#![no_main]
use heifer::{
    DecodeControl, EncodeCodec, EncodeFormat, EncodeOptions, EncodeSpeed, Image, Metadata,
};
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

/// The options of `heifer` for `config`.
fn heifer_options(config: &Config) -> EncodeOptions {
    EncodeOptions::new()
        .with_codec(EncodeCodec::WebP)
        .with_format(match config.lossless {
            true => EncodeFormat::Lossless,
            false => EncodeFormat::Ycbcr420,
        })
        .with_quality(config.quality as u8)
        .with_speed(match config.speed {
            SpeedPreset::Fast => EncodeSpeed::Fast,
            SpeedPreset::Medium => EncodeSpeed::Medium,
            SpeedPreset::Thorough => EncodeSpeed::Thorough,
            _ => EncodeSpeed::Slow,
        })
        .with_max_threads(config.threads)
        .with_sharp_yuv(config.sharp_yuv)
        .with_near_lossless(config.near_lossless)
}

/// What a file written by `heifer` says of itself must be what it was given.
fn check_metadata(file: &[u8], metadata: &Metadata, width: u32, height: u32) {
    let read = heifer::read_metadata(file).expect("readable metadata");
    assert_eq!(read.xmp.as_ref(), metadata.xmp.as_ref());
    assert_eq!(read.icc_profile.as_ref(), metadata.icc_profile.as_ref());
    // The orientation is reset.
    let len = |metadata: &Metadata| metadata.exif.as_ref().map(Vec::len);
    assert_eq!(len(&read), len(metadata));
    let info = heifer::read_info(file).expect("readable header");
    assert_eq!((info.width, info.height), (width, height));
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
    let near = if extra & 128 != 0 { quality % 101 } else { 100 };
    let config = Config::default()
        .with_lossless(lossless)
        .with_near_lossless(near)
        .with_quality(f32::from(quality % 101))
        .with_speed(speed)
        .with_sharp_yuv(extra & 128 != 0)
        .with_threads(threads);

    // Any shape up to 256 pixels wide or high, in a bounded area. The slower presets search the
    // alpha plane of a lossy picture once for each filter: 4096 pixels of noise took over 2 s.
    // They encode lossless pictures and animations many times: 2048 pixels took over 10 s.
    let area = match (animated, flags & 2 != 0) {
        (false, false) => 1 << 12,
        (true, false) => 1 << 11,
        (false, true) if !lossless => 1 << 11,
        (_, true) => 1 << 9,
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
    let with_heifer = flags & 128 != 0;
    let options = heifer_options(&config);
    let loops = u16::from(*quality);
    let metadata = Metadata::new()
        .with_exif([b"II*\0", samples].concat())
        .with_xmp([b"x", samples].concat())
        .with_icc_profile([b"i", samples].concat());
    let image = |rgba: &[u8]| -> Image {
        let data = rgba.iter().map(|&v| v.into()).collect();
        Image::new(width, height, 8, flags & 64 != 0, data)
    };
    if !animated {
        let rgba = picture(0);
        let file = if with_heifer {
            let file = heifer::encode_with_metadata(&image(&rgba), &metadata, &options);
            file.expect("valid picture")
        } else {
            encode(width, height, &rgba, &config).expect("valid picture")
        };
        if with_heifer {
            check_metadata(&file, &metadata, width, height);
        } else if threads > 1 {
            let one = encode(width, height, &rgba, &config.with_threads(1));
            assert!(
                one.as_ref() == Ok(&file),
                "{threads} threads change the file"
            );
        }
        let image = decode_with_threads(&file, u64::MAX, 1).expect("decodable");
        assert_eq!((image.width, image.height), (width, height));
        if lossless && near == 100 {
            assert!(image.rgba == rgba, "lossless pixels differ");
        } else {
            assert!(alpha(&image.rgba) == alpha(&rgba), "alpha differs");
        }
        if lossless {
            let step = (f32::from(100 - near) / 20.0).exp2().round() as u8;
            let pixels = visible(&image.rgba).into_iter().zip(visible(&rgba));
            for (new, old) in pixels {
                let mut pairs = new.iter().zip(old);
                assert!(
                    pairs.all(|(a, b)| a.abs_diff(b) <= (step - 1).max(1)),
                    "{new:?} is not near {old:?} at level {near}"
                );
            }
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
    let animation = |config: &Config| {
        let mut encoder = AnimationEncoder::new(width, height, config).expect("valid size");
        for (t, rgba) in pictures.iter().enumerate() {
            encoder.push(rgba, duration(t)).expect("valid picture");
        }
        encoder.finish().expect("valid animation")
    };
    let bytes = if with_heifer {
        let images: Vec<Image> = pictures.iter().map(|rgba| image(rgba)).collect();
        let seconds: Vec<f64> = (0..images.len())
            .map(|t| f64::from(duration(t)) / 1000.0)
            .collect();
        let options = options.with_loop_count(loops);
        let bytes = heifer::encode_sequence_with_metadata(&images, &seconds, &metadata, &options)
            .expect("valid animation");
        check_metadata(&bytes, &metadata, width, height);
        bytes
    } else {
        animation(&config)
    };
    if !with_heifer && threads > 1 {
        assert!(
            bytes == animation(&config.with_threads(1)),
            "{threads} threads change the animation"
        );
    }
    let file = WebpFile::parse(&bytes).expect("valid file");
    assert_eq!((file.width, file.height), (width, height));
    if with_heifer {
        assert_eq!(file.animation.map(|a| a.loop_count), Some(loops));
    }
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
