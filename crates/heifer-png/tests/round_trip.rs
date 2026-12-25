//! What the encoder writes, the decoder reads back: every sample and every metadata.

mod common;

use std::time::Duration;

use common::{Random, rgba, sound, wide};
use heifer_png::{
    Animation, AnimationInfo, Chromaticities, Cicp, ColorType, ContentLight, EncodeOptions, Error,
    Frame, Image, MasteringDisplay, Metadata, Options, Resolution, SampleData, Samples, Speed,
    Text, decode, decode_rgba8, decode_samples, decode_with_options, encode, encode_animation,
    encode_samples, read_info, read_metadata,
};

const SPEEDS: [Speed; 4] = [Speed::Fastest, Speed::Fast, Speed::Medium, Speed::Slow];

fn at(speed: Speed) -> EncodeOptions {
    let mut options = EncodeOptions::default();
    options.speed = speed;
    options
}

const KINDS: [&str; 7] = ["gradient", "noise", "few", "flat", "clear", "deep", "text"];

/// A picture of 16-bit samples, of which the high byte is a picture too.
fn picture(kind: &str, width: u32, height: u32, channels: u8) -> Vec<u16> {
    let mut random = Random(u64::from(width) << 20 | u64::from(height) << 4 | 3);
    let palette: Vec<u16> = (0..64).map(|_| random.next() as u16).collect();
    let channels = u32::from(channels);
    let mut out = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let pick = random.next() as u16;
            for channel in 0..channels {
                let alpha = channels % 2 == 0 && channel == channels - 1;
                out.push(match kind {
                    "gradient" => ((x * 5 + y * 3 + channel * 40) * 157) as u16,
                    "noise" => random.next() as u16,
                    "few" => palette[usize::from(pick % 11) * 4 + channel as usize],
                    "flat" => 0x3a3a,
                    // Colours under transparent pixels are kept.
                    "clear" if alpha => [0, 0, 65535][usize::from(pick % 3)],
                    "clear" => pick.rotate_left(channel * 3),
                    // Smooth, with low bytes that are not.
                    "deep" => ((x + y + channel) * 256) as u16 | (pick & 255),
                    _ => [0, 65535][usize::from((x / 2 + y / 3) % 5 == 0 || alpha)],
                });
            }
        }
    }
    out
}

fn samples(kind: &str, width: u32, height: u32, channels: u8, deep: bool) -> Samples {
    let values = picture(kind, width, height, channels);
    let data = if deep {
        SampleData::U16(values)
    } else {
        SampleData::U8(values.iter().map(|value| (value >> 8) as u8).collect())
    };
    Samples::new(width, height, channels, data)
}

#[test]
fn every_channel_count_depth_speed_and_size() {
    let sizes = [
        (1, 1),
        (1, 9),
        (9, 1),
        (2, 2),
        (7, 5),
        (8, 8),
        (13, 31),
        (33, 3),
        (67, 41),
    ];
    for (width, height) in sizes {
        for kind in KINDS {
            for channels in 1..=4 {
                for deep in [false, true] {
                    let samples = samples(kind, width, height, channels, deep);
                    for speed in SPEEDS {
                        let what = format!("{kind} {width}x{height}x{channels} {deep} {speed:?}");
                        let file = sound(encode_samples(&samples, &at(speed)))
                            .unwrap_or_else(|error| panic!("{what}: {error}"));
                        let back =
                            decode_samples(&file).unwrap_or_else(|error| panic!("{what}: {error}"));
                        assert_eq!((back.width, back.height), (width, height), "{what}");
                        assert!(rgba(&back) == rgba(&samples), "{what}");
                        let image = decode(&file).unwrap();
                        assert!(wide(&image) == rgba(&samples), "{what}");
                    }
                }
            }
        }
    }
}

#[test]
fn images() {
    for (width, height) in [(1, 1), (6, 11), (40, 23)] {
        for kind in KINDS {
            for alpha in [false, true] {
                let mut data = picture(kind, width, height, 4);
                if !alpha {
                    data.iter_mut().skip(3).step_by(4).for_each(|a| *a = 65535);
                }
                let deep = Image::new(width, height, 16, alpha, data);
                let eight = Image::new(width, height, 8, alpha, deep.to_rgba8());
                for speed in SPEEDS {
                    let file = encode(&deep, &at(speed)).unwrap();
                    assert_eq!(wide(&decode(&file).unwrap()), deep.data, "{kind}");
                    let file = encode(&eight, &at(speed)).unwrap();
                    let back = decode_rgba8(&file).unwrap();
                    assert_eq!(back.data, eight.data, "{kind}");
                    assert!(read_info(&file).unwrap().bit_depth <= 8);
                }
            }
        }
    }
}

/// Depths that PNG does not have are written on 16 bits, and give the same values back.
#[test]
fn images_of_other_depths() {
    for depth in 9..16 {
        let most = (1u32 << depth) - 1;
        let data = picture("noise", 30, 20, 4);
        let data: Vec<u16> = data.iter().map(|value| value >> (16 - depth)).collect();
        let image = Image::new(30, 20, depth, true, data.clone());
        let back = decode(&encode(&image, &at(Speed::Medium)).unwrap()).unwrap();
        assert_eq!(back.bit_depth, 16);
        for (value, back) in data.iter().zip(&back.data) {
            let near = (u32::from(*back) * most + 32767) / 65535;
            assert_eq!(near, u32::from(*value), "{depth} bits");
        }
    }
}

#[test]
fn the_same_bytes_for_every_number_of_threads() {
    let (width, height) = (1200, 700);
    let mut mixed = picture("gradient", width, height, 4);
    let row = width as usize * 4;
    for (index, kind) in ["noise", "few", "text", "clear"].into_iter().enumerate() {
        let other = picture(kind, width, 120, 4);
        let start = (index * 160 + 40) * row;
        mixed[start..start + other.len()].copy_from_slice(&other);
    }
    let data = mixed.iter().map(|value| (value >> 8) as u8).collect();
    let deep = Samples::new(width, height, 4, SampleData::U16(mixed));
    let eight = Samples::new(width, height, 4, SampleData::U8(data));
    for speed in SPEEDS {
        for samples in [&eight, &deep] {
            let write = |max_threads| {
                let mut options = at(speed);
                options.max_threads = max_threads;
                encode_samples(samples, &options).unwrap()
            };
            let file = write(1);
            for max_threads in [2, 10] {
                assert!(write(max_threads) == file, "{speed:?}, {max_threads}");
            }
            for max_threads in [1, 2, 10] {
                let mut options = Options::new();
                options.max_threads = max_threads;
                let image = decode_with_options::<u16>(&file, &options).unwrap();
                assert!(wide(&image) == rgba(samples), "{speed:?}, {max_threads}");
            }
        }
    }
}

/// The colour type is the smallest that keeps every sample.
#[test]
fn small_color_types() {
    // 64x64 pixels of these colours, in no order.
    let write = |colors: &[[u16; 4]]| {
        let mut random = Random(12);
        let mut pixel = |index: usize| match colors.get(index) {
            Some(color) => *color,
            None => colors[random.below(colors.len())],
        };
        let data: Vec<u16> = (0..64 * 64).flat_map(&mut pixel).collect();
        let image = Image::new(64, 64, 16, true, data);
        let file = encode(&image, &at(Speed::Medium)).unwrap();
        assert_eq!(wide(&decode(&file).unwrap()), image.data);
        read_info(&file).unwrap()
    };
    let gray = |level: u16| [level, level, level, 65535];
    for (levels, depth) in [(2, 1), (4, 2), (16, 4), (256, 8)] {
        let step = 65535 / (levels - 1);
        let colors: Vec<_> = (0..levels).map(|level| gray(level * step)).collect();
        let info = write(&colors);
        assert_eq!((info.color_type, info.bit_depth), (ColorType::Gray, depth));
        assert!(!info.has_alpha);
    }
    for (count, depth) in [(2, 1), (3, 2), (5, 4), (17, 8), (200, 8)] {
        let colors: Vec<_> = (0..count)
            .map(|index| [index * 257, 257, 65535 - index * 257, 65535])
            .collect();
        let info = write(&colors);
        assert_eq!(
            (info.color_type, info.bit_depth),
            (ColorType::Palette, depth)
        );
        assert!(!info.has_alpha);
    }
    let many = |alpha: fn(u16) -> u16, red: fn(u16) -> u16| -> Vec<[u16; 4]> {
        (0..1024)
            .map(|index| {
                let gray = index % 256 * 257;
                [red(gray), gray, gray, alpha(index / 256)]
            })
            .collect()
    };
    let info = write(&many(|a| a * 257, |gray| gray));
    assert_eq!((info.color_type, info.bit_depth), (ColorType::GrayAlpha, 8));
    let info = write(&many(|a| a * 257, |gray| 65535 - gray));
    assert_eq!((info.color_type, info.bit_depth), (ColorType::Rgba, 8));
    let deep: Vec<_> = (0..1024).map(|index| gray(index * 63)).collect();
    let info = write(&deep);
    assert_eq!((info.color_type, info.bit_depth), (ColorType::Gray, 16));
}

fn metadata() -> Metadata {
    let mut metadata = Metadata::default();
    metadata.gamma = Some(45455);
    metadata.chromaticities = Some(Chromaticities {
        white: (31270, 32900),
        red: (64000, 33000),
        green: (30000, 60000),
        blue: (15000, 6000),
    });
    metadata.cicp = Some(Cicp {
        primaries: 12,
        transfer: 13,
        matrix: 0,
        full_range: true,
    });
    metadata.exif = Some(b"II*\0\x08\0\0\0\0\0\0\0\0\0".to_vec());
    metadata.xmp = Some("<x:xmpmeta>\u{e9}</x:xmpmeta>".repeat(50).into_bytes());
    metadata.resolution = Some(Resolution {
        x: 2835,
        y: 5670,
        per_metre: true,
    });
    metadata.mastering_display = Some(MasteringDisplay {
        primaries: [(34000, 16000), (13250, 34500), (7500, 3000)],
        white: (15635, 16450),
        max_luminance: 10_000_000,
        min_luminance: 1,
    });
    metadata.content_light = Some(ContentLight {
        max_content: 10_000_000,
        max_frame_average: 4_000_000,
    });
    let text = |keyword: &str, text: &str| Text {
        keyword: keyword.to_owned(),
        text: text.to_owned(),
        ..Text::default()
    };
    let mut translated = text("Title", "Un \u{e9}t\u{e9} \u{2603}");
    translated.language = "fr-FR".to_owned();
    translated.translated_keyword = "Titre".to_owned();
    metadata.texts = vec![
        text("Software", "heifer"),
        text("Author", "Jos\u{e9}"),
        text("Comment", ""),
        text("Comment", &"a long text\n".repeat(400)),
        text("Description", "\u{1f600} \u{65e5}\u{672c}"),
        text("Caf\u{e9}", "a keyword of Latin-1 letters"),
        translated,
    ];
    metadata
}

fn small_samples() -> Samples {
    samples("gradient", 9, 7, 3, false)
}

/// A profile of which only the colour space can be read.
fn icc(space: &[u8; 4]) -> Vec<u8> {
    let mut profile = Random(4).bytes(3000);
    profile[16..20].copy_from_slice(space);
    profile
}

fn every_metadata() -> [Metadata; 5] {
    let mut profile = metadata();
    profile.icc = Some(icc(b"RGB "));
    let mut srgb = metadata();
    srgb.srgb = Some(1);
    let mut shape = Metadata::default();
    shape.resolution = Some(Resolution {
        x: 4,
        y: 3,
        per_metre: false,
    });
    [Metadata::default(), metadata(), profile, srgb, shape]
}

#[test]
fn metadata_of_images() {
    for metadata in every_metadata() {
        for speed in SPEEDS {
            let mut options = at(speed);
            options.metadata = metadata.clone();
            let samples = small_samples();
            let file = encode_samples(&samples, &options).unwrap();
            assert_eq!(read_metadata(&file).unwrap(), metadata);
            assert_eq!(wide(&decode(&file).unwrap()), rgba(&samples));
        }
    }
}

/// A profile of RGB colours has no place in a gray file, nor one of gray levels in an RGB file.
#[test]
fn profiles_and_color_types() {
    let gray = samples("gradient", 9, 7, 1, false);
    let color = samples("gradient", 9, 7, 3, false);
    // The levels of gray, on three channels.
    let SampleData::U8(levels) = &gray.data else {
        unreachable!()
    };
    let data = levels.iter().flat_map(|&level| [level; 3]).collect();
    let gray_rgb = Samples::new(9, 7, 3, SampleData::U8(data));

    let mut options = EncodeOptions::default();
    options.metadata.icc = Some(icc(b"RGB "));
    let file = encode_samples(&gray_rgb, &options).unwrap();
    assert_eq!(rgba(&decode_samples(&file).unwrap()), rgba(&gray));
    let color_type = read_info(&file).unwrap().color_type;
    assert!(matches!(color_type, ColorType::Rgb | ColorType::Palette));
    assert_eq!(read_metadata(&file).unwrap(), options.metadata);
    assert!(invalid(encode_samples(&gray, &options)));

    options.metadata.icc = Some(icc(b"GRAY"));
    for samples in [&gray, &gray_rgb] {
        let file = encode_samples(samples, &options).unwrap();
        assert_eq!(read_info(&file).unwrap().color_type, ColorType::Gray);
        assert_eq!(read_metadata(&file).unwrap(), options.metadata);
    }
    assert!(invalid(encode_samples(&color, &options)));

    options.metadata.icc = Some(icc(b"CMYK"));
    assert!(invalid(encode_samples(&color, &options)));
}

#[test]
fn metadata_of_animations() {
    for metadata in every_metadata() {
        let mut options = at(Speed::Fast);
        options.metadata = metadata.clone();
        let frame = Frame {
            image: Image::<u8>::filled_samples(3, 2, 8, [1, 2, 3, 255]),
            delay: Duration::from_millis(40),
        };
        let file = encode_animation(&[frame.clone(), frame], &options).unwrap();
        assert_eq!(read_metadata(&file).unwrap(), metadata);
    }
}

fn invalid<T>(result: Result<T, Error>) -> bool {
    matches!(result, Err(Error::InvalidInput(_)))
}

#[test]
fn wrong_metadata() {
    let write = |change: fn(&mut Metadata)| {
        let mut options = EncodeOptions::default();
        change(&mut options.metadata);
        encode_samples(&small_samples(), &options)
    };
    fn text(metadata: &mut Metadata, keyword: &str) {
        metadata.texts.push(Text {
            keyword: keyword.to_owned(),
            ..Text::default()
        });
    }
    assert!(write(|metadata| text(metadata, "Title")).is_ok());
    assert!(invalid(write(|metadata| text(metadata, ""))));
    assert!(invalid(write(|metadata| text(metadata, "a\0b"))));
    assert!(invalid(write(|metadata| text(metadata, "\u{2603}"))));
    assert!(invalid(write(|metadata| text(metadata, &"k".repeat(80)))));
    assert!(write(|metadata| text(metadata, &"k".repeat(79))).is_ok());
    assert!(invalid(write(|metadata| metadata.srgb = Some(4))));
}

#[test]
fn wrong_input() {
    let options = EncodeOptions::default();
    let with = |width, height, channels, length| {
        let data = SampleData::U8(vec![0; length]);
        encode_samples(&Samples::new(width, height, channels, data), &options)
    };
    assert!(with(3, 2, 3, 18).is_ok());
    for (width, height, channels, length) in [
        (3, 2, 3, 17),
        (3, 2, 3, 19),
        (3, 2, 3, 0),
        (0, 2, 3, 0),
        (3, 0, 3, 0),
        (3, 2, 0, 0),
        (3, 2, 5, 30),
        (u32::MAX, u32::MAX, 4, 4),
        (1 << 31, 1, 1, 8),
    ] {
        let result = with(width, height, channels, length);
        assert!(invalid(result), "{width}x{height}x{channels}, {length}");
    }
    let image = |depth, length| {
        let image = Image::new(2, 2, depth, true, vec![9u16; length]);
        encode(&image, &options)
    };
    assert!(image(16, 16).is_ok());
    for (depth, length) in [(0, 16), (17, 16), (16, 15), (16, 0), (8, 17)] {
        assert!(invalid(image(depth, length)), "{depth} bits, {length}");
    }
    // Samples above the depth of the image have no meaning, but do not stop anything.
    let _ = encode(&Image::new(2, 2, 10, true, vec![65535u16; 16]), &options);
    let _ = encode(&Image::new(2, 2, 8, true, vec![65535u16; 16]), &options);
}

fn canvas(color: [u8; 4]) -> Image<u8> {
    let mut image = Image::filled_samples(24, 17, 8, color);
    image.has_alpha = true;
    image
}

/// The image with a rectangle of another colour.
fn paint(mut image: Image<u8>, [x, y, width, height]: [usize; 4], color: [u8; 4]) -> Image<u8> {
    for row in image.data.chunks_mut(24 * 4).skip(y).take(height) {
        for pixel in row[x * 4..(x + width) * 4].chunks_mut(4) {
            pixel.copy_from_slice(&color);
        }
    }
    image
}

/// Frames with every kind of change from one to the next.
fn animation() -> Vec<Frame<u8>> {
    let blue = canvas([10, 20, 200, 255]);
    let clear = canvas([0; 4]);
    let hidden = canvas([90, 80, 70, 0]);
    let red = [250, 0, 0, 255];
    let half = [0, 250, 0, 100];
    let mut noise = clear.clone();
    noise.data = Random(3).bytes(noise.data.len());
    let images = vec![
        blue.clone(),
        // Nothing new.
        blue.clone(),
        paint(blue.clone(), [3, 4, 5, 6], red),
        // Back to what was under it, then a corner, a pixel and the whole width.
        blue.clone(),
        paint(blue.clone(), [23, 16, 1, 1], red),
        paint(blue.clone(), [0, 0, 1, 1], half),
        paint(blue.clone(), [0, 8, 24, 1], [10, 20, 200, 254]),
        paint(blue.clone(), [5, 5, 9, 9], [0; 4]),
        paint(blue, [5, 5, 9, 9], [1, 2, 3, 0]),
        clear.clone(),
        hidden.clone(),
        paint(hidden, [2, 2, 3, 3], half),
        paint(clear.clone(), [2, 2, 3, 3], half),
        paint(clear.clone(), [2, 2, 4, 3], half),
        noise.clone(),
        paint(noise.clone(), [7, 1, 2, 15], red),
        noise,
        clear,
    ];
    let delays = [0, 10, 40, 100, 1000, 65_535, 33, 1];
    let delays = delays.into_iter().cycle().map(Duration::from_millis);
    let frame = |(image, delay)| Frame { image, delay };
    images.into_iter().zip(delays).map(frame).collect()
}

fn read<S: heifer_png::Sample>(file: &[u8]) -> (AnimationInfo, Vec<Frame<S>>) {
    let animation = Animation::new(file, &Options::new()).unwrap().unwrap();
    let info = animation.info();
    (info, animation.map(|frame| frame.unwrap()).collect())
}

fn same<S: heifer_png::Sample>(back: &[Frame<S>], frames: &[Frame<S>], what: &str) {
    assert_eq!(back.len(), frames.len(), "{what}");
    for (index, (back, frame)) in back.iter().zip(frames).enumerate() {
        assert!(back.image.data == frame.image.data, "{what}, frame {index}");
        assert_eq!(back.delay, frame.delay, "{what}, frame {index}");
    }
}

#[test]
fn animations() {
    let frames = animation();
    for speed in SPEEDS {
        for plays in [0, 1, 7] {
            let mut options = at(speed);
            options.plays = plays;
            let file = encode_animation(&frames, &options).unwrap();
            let expected = AnimationInfo {
                frames: frames.len() as u32,
                plays,
            };
            assert_eq!(read_info(&file).unwrap().animation, Some(expected));
            let (info, back) = read::<u8>(&file);
            assert_eq!(info, expected);
            same(&back, &frames, &format!("{speed:?}"));
            assert_eq!(decode_rgba8(&file).unwrap().data, frames[0].image.data);
        }
        // Every pair of kinds, in both directions.
        for first in &frames {
            for second in &frames {
                let pair = [first.clone(), second.clone(), first.clone()];
                let file = encode_animation(&pair, &at(speed)).unwrap();
                same(&read(&file).1, &pair, &format!("{speed:?}, pair"));
            }
        }
        let one = &frames[2..3];
        let file = encode_animation(one, &at(speed)).unwrap();
        assert_eq!(decode_rgba8(&file).unwrap().data, one[0].image.data);
    }
}

#[test]
fn animations_of_16_bits() {
    let mut random = Random(77);
    let mut data: Vec<u16> = (0..20 * 10 * 4).map(|_| random.next() as u16).collect();
    let mut frames = Vec::new();
    for index in 0..6 {
        data[index * 90..][..40].fill(index as u16 * 1111);
        frames.push(Frame {
            image: Image::new(20, 10, 16, true, data.clone()),
            delay: Duration::from_millis(20),
        });
    }
    for speed in SPEEDS {
        let file = encode_animation(&frames, &at(speed)).unwrap();
        same(&read(&file).1, &frames, &format!("{speed:?}"));
    }
}

#[test]
fn an_animation_costs_only_its_changes() {
    let base = Image::new(300, 200, 8, false, {
        let mut data = Random(1).bytes(300 * 200 * 4);
        data.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
        data
    });
    let frames: Vec<_> = (0..10)
        .map(|index| {
            let mut image = base.clone();
            image.data[index * 5000..][..3].fill(7);
            let delay = Duration::from_millis(50);
            Frame { image, delay }
        })
        .collect();
    for speed in SPEEDS {
        let one = encode_animation(&frames[..1], &at(speed)).unwrap().len();
        let all = encode_animation(&frames, &at(speed)).unwrap();
        assert!(
            all.len() < one * 3 / 2,
            "{speed:?}: {} and {one}",
            all.len()
        );
        same(&read(&all).1, &frames, &format!("{speed:?}"));
    }
}

#[test]
fn threads_do_not_change_animations() {
    let kinds = ["gradient", "few", "clear"];
    let frames: Vec<_> = kinds
        .into_iter()
        .map(|kind| {
            let image = Image::new(1000, 700, 16, true, picture(kind, 1000, 700, 4));
            let image = Image::new(1000, 700, 8, true, image.to_rgba8());
            let delay = Duration::from_millis(50);
            Frame { image, delay }
        })
        .collect();
    let write = |max_threads| {
        let mut options = at(Speed::Fast);
        options.max_threads = max_threads;
        encode_animation(&frames, &options).unwrap()
    };
    let file = write(1);
    assert!(write(2) == file && write(10) == file);
    same(&read(&file).1, &frames, "threads");
}

#[test]
fn wrong_animations() {
    let options = EncodeOptions::default();
    let frame = |width| Frame {
        image: Image::<u8>::filled_samples(width, 2, 8, [1, 2, 3, 255]),
        delay: Duration::from_millis(40),
    };
    assert!(invalid(encode_animation::<u8>(&[], &options)));
    assert!(invalid(encode_animation(&[frame(2), frame(3)], &options)));
    let mut short = frame(2);
    short.image.data.pop();
    assert!(invalid(encode_animation(&[frame(2), short], &options)));
    // Longer than the format can say: it must not become a short one.
    let mut long = frame(2);
    long.delay = Duration::from_secs(65_536);
    assert!(invalid(encode_animation(
        &[frame(2), long.clone()],
        &options
    )));
    long.delay = Duration::from_secs(65_535);
    let file = encode_animation(&[frame(2), long.clone()], &options).unwrap();
    assert_eq!(read::<u8>(&file).1[1].delay, long.delay);
    let mut forever = EncodeOptions::default();
    forever.plays = 1 << 31;
    assert!(invalid(encode_animation(&[frame(2)], &forever)));
    let deep = |bit_depth| Frame {
        image: Image::<u16>::filled_samples(2, 2, bit_depth, [1, 2, 3, 1023]),
        delay: Duration::ZERO,
    };
    assert!(invalid(encode_animation(&[deep(10), deep(12)], &options)));
}

/// Threads see more or less of the alpha samples that do not count: the file must not show it.
#[test]
fn unused_alpha_does_not_change_animations() {
    let mut random = Random(5);
    let side = 1024;
    // One colour for all the clear pixels, that no other pixel has.
    let mut data: Vec<u8> = (0..side * side * 4)
        .map(|_| random.next() as u8 | 1)
        .collect();
    for (at, pixel) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        pixel[3] = 255;
        if at % 5 == 0 {
            *pixel = [0; 4];
        }
    }
    let file = |unused: u8, threads: usize| {
        let mut other = data.clone();
        for (place, pixel) in other.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel[0] |= 1;
            pixel[3] = if place > 200_000 { unused } else { 255 };
        }
        let frames = [(true, data.clone()), (false, other)].map(|(alpha, data)| Frame {
            image: Image::<u8>::new(side, side, 8, alpha, data),
            delay: Duration::ZERO,
        });
        let mut options = at(Speed::Fast);
        options.max_threads = threads;
        encode_animation(&frames, &options).unwrap()
    };
    let clean = file(255, 1);
    for threads in 1..7 {
        assert!(file(7, threads) == clean, "{threads} threads");
    }
}
