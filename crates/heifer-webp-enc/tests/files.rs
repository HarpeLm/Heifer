//! Whole files, still and animated, read by libwebp's tools: `webpinfo` must accept them, and what
//! `dwebp` and `webpmux` take out of them must be the input. Skipped when the tools are missing.

use std::path::{Path, PathBuf};
use std::process::Command;

use heifer_webp_dec::container::{Bitstream, WebpFile};
use heifer_webp_enc::{AnimationEncoder, Config, Error, SpeedPreset, encode};

const SPEEDS: [SpeedPreset; 4] = [
    SpeedPreset::Fast,
    SpeedPreset::Medium,
    SpeedPreset::Thorough,
    SpeedPreset::Slow,
];

fn tools() -> bool {
    let found = ["dwebp", "webpinfo", "webpmux"]
        .iter()
        .all(|tool| Command::new(tool).arg("-version").output().is_ok());
    if !found {
        eprintln!("skipped: libwebp's tools are missing");
    }
    found
}

fn scratch(name: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("files-{name}"))
}

fn run(tool: &str, args: &[&str]) -> String {
    let output = Command::new(tool).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{tool} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Writes a file and checks its structure.
fn write(name: &str, file: &[u8]) -> String {
    let path = scratch(name).to_str().unwrap().to_owned();
    std::fs::write(&path, file).unwrap();
    let info = run("webpinfo", &[&path]);
    assert!(info.contains("No error detected"), "{name}: {info}");
    assert!(!info.contains("Warning"), "{name}: {info}");
    path
}

/// The RGBA pixels that `dwebp` finds in a file.
fn dwebp(path: &str) -> Vec<u8> {
    let output = format!("{path}.pam");
    run("dwebp", &["-quiet", "-pam", path, "-o", &output]);
    let pam = std::fs::read(&output).unwrap();
    let header = pam.windows(7).position(|w| w == b"ENDHDR\n").unwrap() + 7;
    pam[header..].to_vec()
}

fn picture(width: u32, height: u32, pixel: impl Fn(i32, i32) -> [i32; 4]) -> Vec<u8> {
    (0..height as i32)
        .flat_map(|y| (0..width as i32).map(move |x| (x, y)))
        .flat_map(|(x, y)| pixel(x, y).map(|v| v.clamp(0, 255) as u8))
        .collect()
}

/// Texture and shades.
fn photo(x: i32, y: i32) -> [i32; 4] {
    let grain = ((x * 7919) ^ (y * 104_729)).wrapping_mul(0x2545_f491) >> 28;
    let v = 120 + ((x as f32 / 9.0).sin() * (y as f32 / 13.0).cos() * 50.0) as i32 + grain;
    [v, v * 3 / 4 + 20, 220 - v, 255]
}

/// The photo in a disc with a soft edge, and noise under what is fully transparent.
fn cut_out(x: i32, y: i32) -> [i32; 4] {
    let [r, g, b, _] = photo(x, y);
    let distance = (((x - 45) * (x - 45) + (y - 30) * (y - 30)) as f32).sqrt();
    let alpha = ((28.0 - distance) * 60.0).clamp(0.0, 255.0) as i32;
    if alpha == 0 {
        return [x * y * 31 % 256, x * 97 % 256, y * 57 % 256, 0];
    }
    [r, g, b, alpha]
}

/// Root of the mean squared error of the visible pixels.
fn error(a: &[u8], b: &[u8]) -> f64 {
    let visible = a.chunks_exact(4).zip(b.chunks_exact(4));
    let (mut sum, mut count) = (0.0, 0.0);
    for (a, b) in visible.filter(|(a, _)| a[3] != 0) {
        for i in 0..3 {
            sum += (f64::from(a[i]) - f64::from(b[i])).powi(2);
            count += 1.0;
        }
    }
    if count == 0.0 {
        return 0.0;
    }
    f64::sqrt(sum / count)
}

fn alpha(rgba: &[u8]) -> Vec<u8> {
    rgba.iter().skip(3).step_by(4).copied().collect()
}

#[test]
fn still_files_decode() {
    if !tools() {
        return;
    }
    let (width, height) = (91, 61);
    let metadata = Config::default()
        .with_icc(Some(b"profile"))
        .with_exif(Some(b"MM\0*"))
        .with_xmp(Some(b"<x/>"));
    let opaque = picture(width, height, photo);
    let translucent = picture(width, height, cut_out);
    let clear = picture(width, height, |x, _| [x, 1, 2, 0]);
    let pictures = [
        ("opaque", &opaque),
        ("cut", &translucent),
        ("clear", &clear),
    ];
    for (name, rgba) in pictures {
        for (extended, config) in [(false, Config::default()), (true, metadata)] {
            for speed in SPEEDS {
                for lossless in [false, true] {
                    let config = config.with_speed(speed).with_lossless(lossless);
                    let file = encode(width, height, rgba, &config).unwrap();
                    let simple = !extended && (lossless || name == "opaque");
                    assert_eq!(&file[12..16] != b"VP8X", simple, "{name}, {config:?}");
                    let parsed = WebpFile::parse(&file).unwrap();
                    assert_eq!(parsed.has_alpha, name != "opaque");
                    assert_eq!(parsed.icc, config.icc);
                    assert_eq!(parsed.exif, config.exif);
                    assert_eq!(parsed.xmp, config.xmp);
                    let lossy = matches!(parsed.frames[0].bitstream, Bitstream::Lossy(_));
                    assert_eq!(lossy, !lossless);

                    let decoded = dwebp(&write(&format!("still-{name}.webp"), &file));
                    if lossless {
                        assert!(decoded == *rgba, "{name}, {config:?}: pixels differ");
                    } else {
                        assert_eq!(alpha(&decoded), alpha(rgba), "{name}, {config:?}");
                        let error = error(rgba, &decoded);
                        assert!(error < 12.0, "{name}, {config:?}: error {error}");
                    }
                }
            }
        }
    }
}

#[test]
fn hidden_colours_cost_nothing() {
    let (width, height) = (91, 61);
    let noisy = picture(width, height, cut_out);
    let mut black = noisy.clone();
    for px in black.chunks_exact_mut(4).filter(|px| px[3] == 0) {
        px.fill(0);
    }
    let config = Config::default();
    let file = encode(width, height, &noisy, &config).unwrap();
    assert!(file == encode(width, height, &black, &config).unwrap());
}

struct Shown {
    canvas: Vec<u8>,
    duration: u32,
}

/// Plays an animation by the rules of RFC 9649 §2.7.1.1, on a transparent canvas.
fn play(name: &str, file: &[u8]) -> Vec<Shown> {
    let path = write(name, file);
    let parsed = WebpFile::parse(file).unwrap();
    let (width, height) = (parsed.width as usize, parsed.height as usize);
    let mut canvas = vec![0u8; width * height * 4];
    let mut out = Vec::new();
    for (i, frame) in parsed.frames.iter().enumerate() {
        let (number, one) = ((i + 1).to_string(), format!("{path}.frame.webp"));
        run("webpmux", &["-get", "frame", &number, &path, "-o", &one]);
        let decoded = dwebp(&one);
        assert_eq!(decoded.len(), (frame.width * frame.height * 4) as usize);
        let at = |x: u32, y: u32| ((frame.y + y) as usize * width + (frame.x + x) as usize) * 4;
        let positions = || (0..frame.height).flat_map(|y| (0..frame.width).map(move |x| (x, y)));
        for ((x, y), px) in positions().zip(decoded.chunks_exact(4)) {
            let old = &mut canvas[at(x, y)..][..4];
            match px[3] {
                0 if frame.blend => {}
                0 => old.fill(0),
                // As libwebp does.
                1..=254 if frame.blend => {
                    let a = u32::from(px[3]);
                    let kept = (u32::from(old[3]) * (256 - a)) >> 8;
                    for (old, &new) in old.iter_mut().zip(&px[..3]) {
                        *old = ((u32::from(new) * a + u32::from(*old) * kept) / (a + kept)) as u8;
                    }
                    old[3] = (a + kept) as u8;
                }
                1..=254 => old.copy_from_slice(px),
                255 => old.copy_from_slice(px),
            }
        }
        out.push(Shown {
            canvas: canvas.clone(),
            duration: frame.duration_ms,
        });
        if frame.dispose {
            for (x, y) in positions() {
                canvas[at(x, y)..][..4].fill(0);
            }
        }
    }
    out
}

const WIDTH: u32 = 91;
const HEIGHT: u32 = 61;

fn animate(pictures: &[Vec<u8>], config: &Config<'_>) -> Vec<u8> {
    let mut animation = AnimationEncoder::new(WIDTH, HEIGHT, config).unwrap();
    for (i, rgba) in pictures.iter().enumerate() {
        animation.push(rgba, 10 + i as u32).unwrap();
    }
    animation.finish().unwrap()
}

/// Every kind of change, at places and with sizes that are not aligned with anything.
fn sequences() -> Vec<(&'static str, Vec<Vec<u8>>)> {
    let sequence = |count: i32, pixel: fn(i32, i32, i32) -> [i32; 4]| -> Vec<Vec<u8>> {
        (0..count)
            .map(|t| picture(WIDTH, HEIGHT, |x, y| pixel(t, x, y)))
            .collect()
    };
    fn inside(t: i32, x: i32, y: i32) -> bool {
        (x - 9 - 7 * t).pow(2) + (y - 20 - 3 * t).pow(2) < 90
    }
    vec![
        (
            "sprite",
            sequence(9, |t, x, y| match inside(t, x, y) {
                true => [250, 200 - x, 30, 255],
                false => photo(x, y),
            }),
        ),
        (
            "over nothing",
            sequence(9, |t, x, y| match inside(t, x, y) {
                true => [250, 200 - x, 30, 160 + 10 * t],
                false => [x, y, t, 0],
            }),
        ),
        (
            "appears and disappears",
            sequence(8, |t, x, y| {
                let [r, g, b, _] = photo(x, y);
                match t {
                    0 | 5 => [9, 9, 9, 0],
                    1 | 4 => cut_out(x, y),
                    2 => [r, g, b, 255],
                    3 => [r, g, b, if x < 40 { 0 } else { 255 }],
                    6 => [r, g, b, if y > 33 { 90 } else { 255 }],
                    _ => [r, g, b, if y > 33 && x != 90 { 90 } else { 255 }],
                }
            }),
        ),
        (
            "grows over translucent",
            sequence(6, |t, x, y| {
                let [r, g, b, _] = photo(x, y);
                [r, g, b, if x + y / 3 < 9 * t + 5 { 255 } else { 100 }]
            }),
        ),
        (
            "all changes",
            sequence(5, |t, x, y| photo(x + 5 * t, y + 3 * t)),
        ),
        (
            "corners",
            sequence(6, |t, x, y| {
                let corner = [(90, 60), (0, 0), (90, 0), (0, 60), (90, 60)];
                match corner.get(t as usize) == Some(&(x, y)) {
                    true => [255, 0, 0, 255],
                    false => [0, 90, 200, 255],
                }
            }),
        ),
        (
            "drawing",
            sequence(8, |t, x, y| match (x / 8 + y / 8 + t) % 5 {
                0 => [255, 255, 255, 255],
                1 if x % 7 == t => [0, 0, 0, 255],
                _ => [40, 120, 200, 255],
            }),
        ),
    ]
}

/// What a sequence shows: without repetitions, nor colours where it is transparent.
fn expected(pictures: &[Vec<u8>]) -> Vec<Shown> {
    let mut out: Vec<Shown> = Vec::new();
    for (i, rgba) in pictures.iter().enumerate() {
        let mut canvas = rgba.clone();
        for px in canvas.chunks_exact_mut(4).filter(|px| px[3] == 0) {
            px.fill(0);
        }
        let duration = 10 + i as u32;
        match out.last_mut() {
            Some(last) if last.canvas == canvas => last.duration += duration,
            _ => out.push(Shown { canvas, duration }),
        }
    }
    out
}

#[test]
fn lossless_animations_are_exact() {
    if !tools() {
        return;
    }
    for (name, pictures) in sequences() {
        for speed in SPEEDS {
            let config = Config::default().with_lossless(true).with_speed(speed);
            let file = animate(&pictures, &config);
            let shown = play(&format!("exact {name}.webp"), &file);
            let expected = expected(&pictures);
            assert_eq!(shown.len(), expected.len(), "{name}");
            for (i, (a, b)) in shown.iter().zip(&expected).enumerate() {
                assert!(a.canvas == b.canvas, "{name}, {speed:?}: frame {i} differs");
                assert_eq!(a.duration, b.duration, "{name}, {speed:?}: frame {i}");
            }
        }
    }
}

/// What is shown at the time of each picture of a sequence, given how long they last.
fn sampled(shown: &[Shown], durations: impl Iterator<Item = u32>) -> Vec<&[u8]> {
    let mut ends = shown.iter().scan(0, |time, frame| {
        *time += frame.duration;
        Some((*time, &frame.canvas[..]))
    });
    let mut current = ends.next().unwrap();
    let mut time = 0;
    durations
        .map(|duration| {
            while time >= current.0 {
                current = ends.next().unwrap();
            }
            time += duration;
            current.1
        })
        .collect()
}

/// The picture as a lossy still, decoded.
fn still(rgba: &[u8], config: &Config<'_>) -> Vec<u8> {
    let config = heifer_webp_enc::vp8::Config::default()
        .with_quality(config.quality)
        .with_speed(config.speed);
    let data = heifer_webp_enc::vp8::encode(WIDTH, HEIGHT, rgba, &config).unwrap();
    heifer_webp_dec::vp8::decode(&data, u64::MAX)
        .unwrap()
        .to_rgba()
}

/// Pixels of the 8×8 block at `x`, `y`.
fn block(rgba: &[u8], x: usize, y: usize) -> Vec<u8> {
    let row = WIDTH as usize * 4;
    let rows = rgba.chunks_exact(row).skip(y).take(8);
    rows.flat_map(|row| &row[x * 4..(x * 4 + 32).min(row.len())])
        .copied()
        .collect()
}

/// Faint changes may be late, but not missing: neither a detail that appears nor the trail of one
/// that leaves.
#[test]
fn faint_changes_do_not_stay_missing() {
    if !tools() {
        return;
    }
    const COUNT: usize = 40;
    /// Pictures of 40 ms after which nothing may be missing.
    const LATE: usize = 9;
    let patch: fn(i32, i32, i32) -> bool =
        |t, x, y| (5..20).contains(&t) && (20..52).contains(&x) && (10..30).contains(&y);
    let sprite = |t: i32, x: i32, y: i32| (x - 10 - 2 * t).pow(2) + (y - 30).pow(2) < 80;
    for (name, inside) in [("patch", patch), ("sprite", sprite)] {
        for contrast in [6, 8, 10] {
            let pictures: Vec<Vec<u8>> = (0..COUNT as i32)
                .map(|t| {
                    picture(WIDTH, HEIGHT, |x, y| {
                        let v = 128 + if inside(t, x, y) { contrast } else { 0 };
                        [v, v, v + 4, 255]
                    })
                })
                .collect();
            for quality in [30.0, 50.0, 75.0] {
                let config = Config::default().with_quality(quality);
                let mut animation = AnimationEncoder::new(WIDTH, HEIGHT, &config).unwrap();
                for rgba in &pictures {
                    animation.push(rgba, 40).unwrap();
                }
                let shown = play("faint.webp", &animation.finish().unwrap());
                let shown = sampled(&shown, [40; COUNT].into_iter());
                let blocks = || {
                    (0..61)
                        .step_by(8)
                        .flat_map(|y| (0..91).step_by(8).map(move |x| (x, y)))
                };
                let worst_still = pictures
                    .iter()
                    .map(|rgba| (rgba, still(rgba, &config)))
                    .flat_map(|(rgba, still)| {
                        blocks().map(move |(x, y)| error(&block(rgba, x, y), &block(&still, x, y)))
                    })
                    .fold(0.0, f64::max);
                for t in LATE..COUNT {
                    for (x, y) in blocks() {
                        let source = block(&pictures[t], x, y);
                        let steady = pictures[t - LATE..t]
                            .iter()
                            .all(|old| block(old, x, y) == source);
                        let error = error(&source, &block(shown[t], x, y));
                        assert!(
                            !steady || error <= worst_still + 1.0,
                            "{name}, contrast {contrast}, quality {quality}, picture {t}, block at \
                             {x},{y}: error {error} against {worst_still}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn lossy_animations_stay_close() {
    if !tools() {
        return;
    }
    let mut sequences = sequences();
    // Changes too small to see from one picture to the next must not add up.
    let fade = (0..60)
        .map(|t| {
            picture(WIDTH, HEIGHT, |x, y| {
                let [r, g, b, a] = photo(x, y);
                [r - t, g - t, b - t, a]
            })
        })
        .collect();
    sequences.push(("fade", fade));
    for (name, pictures) in sequences {
        for speed in SPEEDS {
            for quality in [30.0, 85.0] {
                let config = Config::default().with_quality(quality).with_speed(speed);
                let file = animate(&pictures, &config);
                let shown = play(&format!("close {name}.webp"), &file);
                for (i, (rgba, shown)) in pictures
                    .iter()
                    .zip(sampled(&shown, 10..10 + pictures.len() as u32))
                    .enumerate()
                {
                    let what = format!("{name}, {speed:?}, quality {quality}, picture {i}");
                    assert!(alpha(rgba) == alpha(shown), "{what}: alpha differs");
                    let still = error(rgba, &still(rgba, &config));
                    let animated = error(rgba, shown);
                    let margin = if quality > 50.0 { 5.0 } else { 12.0 };
                    assert!(
                        animated <= still + margin,
                        "{what}: error {animated} against {still}"
                    );
                }
            }
        }
    }
}

/// Rectangles of any opacity that come and go over a picture, and changes of all of it: whatever a
/// frame leaves, codes or blends, the alpha shown is that of the picture.
#[test]
fn alpha_is_exact_in_animations() {
    if !tools() {
        return;
    }
    for seed in 1..=24 {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed);
        let mut random = |limit: i32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 33) as i32 % limit
        };
        let (width, height) = (70 + random(140), 50 + random(120));
        let shape = seed % 4;
        let mut rgba = picture(width as u32, height as u32, |x, y| {
            let [r, g, b, _] = photo(x, y);
            let distance = (x - width / 2).pow(2) + (y - height / 2).pow(2);
            let alpha = match shape {
                0 | 1 => 255,
                2 => 255 * i32::from(distance < height * height / 9),
                _ => 255 - distance / 40,
            };
            [r, g, b, alpha]
        });
        let mut pictures = Vec::new();
        for _ in 0..8 {
            let kind = random(6);
            let (left, top) = (random(width), random(height));
            let (right, bottom) = (left + 1 + random(60), top + 1 + random(60));
            let colour = [0; 4].map(|_| random(256) as u8);
            let shift = random(25) - 12;
            for (i, px) in (0..).zip(rgba.chunks_exact_mut(4)) {
                let (x, y) = (i % width, i / width);
                let inside = (left..right).contains(&x) && (top..bottom).contains(&y);
                match kind {
                    0 | 1 if inside => px.copy_from_slice(&colour),
                    2 if inside => px[3] = 0,
                    3 if inside => px[3] = 255,
                    4 | 5 => {
                        for v in &mut px[..3] {
                            *v = (i32::from(*v) + shift).clamp(0, 255) as u8;
                        }
                    }
                    _ => {}
                }
            }
            pictures.push(rgba.clone());
        }
        for speed in SPEEDS {
            let config = Config::default().with_speed(speed);
            let mut animation =
                AnimationEncoder::new(width as u32, height as u32, &config).unwrap();
            for rgba in &pictures {
                animation.push(rgba, 100).unwrap();
            }
            let shown = play("alpha.webp", &animation.finish().unwrap());
            let shown = sampled(&shown, pictures.iter().map(|_| 100));
            for (i, (rgba, shown)) in pictures.iter().zip(shown).enumerate() {
                let same = alpha(rgba) == alpha(shown);
                assert!(same, "seed {seed}, {speed:?}: alpha of picture {i} differs");
            }
        }
    }
}

/// Fades to a colour take next to nothing, even around something else that changes.
#[test]
fn fades_are_cheap_and_close() {
    if !tools() {
        return;
    }
    // Not made of whole blocks.
    let (width, height) = (203, 149);
    let pictures: Vec<_> = (0..14)
        .map(|t| {
            picture(width, height, |x, y| {
                if t > 6 && (40..71).contains(&x) && (50..83).contains(&y) {
                    return [240, 230 - x, 20 + 5 * t, 255];
                }
                let texture = (x * 7919 + y * 104_729) % 61;
                let [r, g, b, _] = photo(x, y);
                [r, g, b, 0].map(|v| (v + texture) * (16 - t) / 20 + 40 * t / 20)
            })
        })
        .map(|mut rgba| {
            rgba.chunks_exact_mut(4).for_each(|px| px[3] = 255);
            rgba
        })
        .collect();
    for speed in SPEEDS {
        let config = Config::default().with_speed(speed);
        let mut animation = AnimationEncoder::new(width, height, &config).unwrap();
        for rgba in &pictures {
            animation.push(rgba, 100).unwrap();
        }
        let file = animation.finish().unwrap();
        let shown = play("fades.webp", &file);
        let shown = sampled(&shown, pictures.iter().map(|_| 100));
        let first = error(&pictures[0], shown[0]);
        for (i, (rgba, shown)) in pictures.iter().zip(shown).enumerate() {
            let error = error(rgba, shown);
            assert!(
                error <= first + 5.0,
                "{speed:?}, picture {i}: error {error}"
            );
        }
        let alone = heifer_webp_enc::vp8::encode(
            width,
            height,
            &pictures[0],
            &heifer_webp_enc::vp8::Config::default().with_speed(speed),
        );
        let alone = alone.unwrap().len();
        assert!(
            file.len() < 4 * alone,
            "{speed:?}: {} against {alone}",
            file.len()
        );
    }
}

#[test]
fn threads_do_not_change_animations() {
    for (name, pictures) in sequences() {
        for speed in SPEEDS {
            for lossless in [false, true] {
                let config = Config::default().with_speed(speed).with_lossless(lossless);
                let one = animate(&pictures, &config.with_threads(1));
                for threads in [2, 0] {
                    let many = animate(&pictures, &config.with_threads(threads));
                    assert!(one == many, "{name}, {config:?}: {threads} threads");
                }
            }
        }
    }
}

#[test]
fn repeated_pictures_last_longer() {
    const LONGEST: u32 = (1 << 24) - 1;
    let red = [255, 0, 0, 255].repeat(6);
    let blue = [0, 0, 255, 255].repeat(6);
    for lossless in [false, true] {
        let config = Config::default().with_lossless(lossless);
        let mut animation = AnimationEncoder::new(3, 2, &config)
            .unwrap()
            .with_loop_count(7);
        for (rgba, duration) in [
            (&red, 5),
            (&red, 0),
            (&red, 6),
            (&blue, 1),
            (&blue, LONGEST - 1),
            (&blue, 1),
            (&blue, 2),
            (&red, LONGEST),
        ] {
            animation.push(rgba, duration).unwrap();
        }
        let file = animation.finish().unwrap();
        let parsed = WebpFile::parse(&file).unwrap();
        assert_eq!(parsed.animation.unwrap().loop_count, 7);
        assert_eq!(parsed.animation.unwrap().background, [0; 4]);
        let durations: Vec<u32> = parsed.frames.iter().map(|f| f.duration_ms).collect();
        assert_eq!(durations, [11, LONGEST, 3, LONGEST]);
        if tools() {
            let shown = play("repeated.webp", &file);
            let want = [&red, &blue, &blue, &red];
            for (shown, want) in shown.iter().zip(want) {
                assert!(error(want, &shown.canvas) < 6.0);
            }
        }
    }
}

#[test]
fn animations_keep_metadata() {
    let config = Config::default()
        .with_icc(Some(b"icc"))
        .with_exif(Some(b"exif"))
        .with_xmp(Some(b"xmp"));
    let mut animation = AnimationEncoder::new(1, 1, &config).unwrap();
    animation.push(&[1, 2, 3, 255], 0).unwrap();
    let file = animation.finish().unwrap();
    let parsed = WebpFile::parse(&file).unwrap();
    assert_eq!(parsed.icc, Some(&b"icc"[..]));
    assert_eq!(parsed.exif, Some(&b"exif"[..]));
    assert_eq!(parsed.xmp, Some(&b"xmp"[..]));
    if tools() {
        write("metadata.webp", &file);
    }
}

#[test]
fn bad_input_is_an_error() {
    let config = Config::default();
    let invalid = |r: Result<Vec<u8>, Error>| matches!(r, Err(Error::InvalidInput(_)));
    for lossless in [false, true] {
        let config = config.with_lossless(lossless);
        assert!(invalid(encode(0, 1, &[], &config)));
        assert!(invalid(encode(2, 2, &[0; 15], &config)));
        assert!(matches!(
            encode(16384, 1, &[0; 16384 * 4], &config),
            Err(Error::Unsupported(_))
        ));
        assert!(AnimationEncoder::new(1, 0, &config).is_err());
        assert!(AnimationEncoder::new(1, 16384, &config).is_err());
        let empty = AnimationEncoder::new(2, 2, &config).unwrap();
        assert!(invalid(empty.finish()));

        // A refused picture changes nothing.
        let mut animation = AnimationEncoder::new(2, 2, &config).unwrap();
        assert!(animation.push(&[0; 15], 1).is_err());
        assert!(animation.push(&[0; 17], 1).is_err());
        assert!(animation.push(&[0; 16], 1 << 24).is_err());
        animation.push(&[9; 16], 1).unwrap();
        let file = animation.finish().unwrap();
        assert_eq!(WebpFile::parse(&file).unwrap().frames.len(), 1);
    }
    for quality in [-1.0, 100.5, f32::NAN] {
        let config = config.with_quality(quality);
        assert!(invalid(encode(1, 1, &[0; 4], &config)));
        assert!(AnimationEncoder::new(1, 1, &config).is_err());
    }
}
