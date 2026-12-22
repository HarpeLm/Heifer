//! Lossless streams decoded by libwebp's `dwebp` must give back the input pixels.
//!
//! The tests that need `dwebp` skip when it is not installed; set `HEIFER_DWEBP` to use another
//! binary. `cwebp` and `webpinfo` are looked for next to it.

use heifer_webp_enc::vp8l::{encode, encode_alpha};
use heifer_webp_enc::{Config, Error, SpeedPreset, riff};
use std::path::{Path, PathBuf};
use std::process::Command;

const PRESETS: [SpeedPreset; 4] = [
    SpeedPreset::Fast,
    SpeedPreset::Medium,
    SpeedPreset::Thorough,
    SpeedPreset::Slow,
];

/// Path of a libwebp tool, or none when it cannot run.
fn tool(name: &str) -> Option<PathBuf> {
    let dwebp = PathBuf::from(std::env::var_os("HEIFER_DWEBP").unwrap_or_else(|| "dwebp".into()));
    let path = if name == "dwebp" {
        dwebp
    } else {
        dwebp.with_file_name(name)
    };
    let runs = Command::new(&path).arg("-version").output().is_ok();
    if !runs {
        eprintln!("skipped: {name} not found");
    }
    runs.then_some(path)
}

fn scratch(name: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(name)
}

/// The RGBA pixels that `dwebp` reads from a file.
fn dwebp(dwebp: &Path, name: &str, file: &[u8]) -> Vec<u8> {
    let (input, output) = (
        scratch(&format!("{name}.webp")),
        scratch(&format!("{name}.pam")),
    );
    std::fs::write(&input, file).unwrap();
    let run = Command::new(dwebp)
        .args(["-quiet", "-pam"])
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    assert!(run.status.success(), "{name}: dwebp refuses the file");
    let pam = std::fs::read(&output).unwrap();
    let header = pam.windows(7).position(|w| w == b"ENDHDR\n").unwrap() + 7;
    pam[header..].to_vec()
}

fn check(tool: &Path, name: &str, width: u32, height: u32, rgba: &[u8], speed: SpeedPreset) {
    let payload = encode(width, height, rgba, speed, 0).unwrap();
    let file = riff::file(&[(*b"VP8L", &payload)]).unwrap();
    let decoded = dwebp(tool, name, &file);
    assert!(
        decoded == rgba,
        "{name}, {width}x{height}, {speed:?}: pixels differ"
    );
}

/// Small deterministic generator (xorshift).
struct Random(u32);

impl Random {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
}

fn picture(width: u32, height: u32, mut pixel: impl FnMut(u32, u32) -> [u8; 4]) -> Vec<u8> {
    (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .flat_map(|(x, y)| pixel(x, y))
        .collect()
}

/// Smooth colours with a little noise and an alpha ramp: what the predictors are for.
fn photo(width: u32, height: u32) -> Vec<u8> {
    let mut random = Random(7);
    picture(width, height, |x, y| {
        let noise = random.next() % 5;
        let wave = (x as f32 / 23.0).sin() * 50.0 + (y as f32 / 31.0).cos() * 60.0 + 120.0;
        let v = wave as u32 + noise;
        let (g, b, a) = (v / 2 + x / 9, 255 - v, 255 - y % 200);
        [v as u8, g as u8, b as u8, a as u8]
    })
}

/// Blocks of flat colour with a repeated motif, in at most `colours` colours.
fn graphic(width: u32, height: u32, colours: u32) -> Vec<u8> {
    picture(width, height, |x, y| {
        let c = if (x / 40 + y / 24) % 3 == 0 {
            (x % 13 * (y % 11)) % 7
        } else {
            x / 3 * 5 + y / 24
        };
        let c = (c % colours).wrapping_mul(0x9e37_79b1);
        let alpha = if c & 8 == 0 { 255 } else { 90 };
        [c as u8, (c >> 8) as u8, (c >> 16) as u8, alpha]
    })
}

#[test]
fn dwebp_gives_back_the_pixels() {
    let Some(tool) = tool("dwebp") else { return };
    for speed in PRESETS {
        check(&tool, "photo", 301, 203, &photo(301, 203), speed);
        // Around the palette sizes where indices are packed.
        for colours in [1, 2, 3, 4, 5, 16, 17, 255, 256, 257, 3000] {
            let rgba = graphic(1333, 50, colours);
            check(&tool, "graphic", 1333, 50, &rgba, speed);
        }
        let mut random = Random(99);
        let noise = picture(90, 70, |_, _| random.next().to_le_bytes());
        check(&tool, "noise", 90, 70, &noise, speed);
        // Colours under a zero alpha are kept.
        let hidden = picture(90, 70, |x, _| {
            let [r, g, b, _] = random.next().to_le_bytes();
            [r, g, b, if x < 60 { 0 } else { 200 }]
        });
        check(&tool, "hidden", 90, 70, &hidden, speed);
    }
}

#[test]
fn odd_sizes_decode() {
    let Some(tool) = tool("dwebp") else { return };
    let small = (1..=18).map(|n| (n, 37 - n));
    let thin = [
        (1, 1),
        (1, 400),
        (400, 1),
        (2, 1),
        (1, 2),
        (16383, 2),
        (2, 16383),
        (3, 700),
    ];
    for (w, h) in small.chain(thin) {
        for speed in PRESETS {
            check(&tool, "size", w, h, &photo(w, h), speed);
            check(&tool, "size", w, h, &graphic(w, h, 6), speed);
            check(&tool, "size", w, h, &graphic(w, h, 400), speed);
        }
    }
}

/// Each row is the one above moved by a pixel, once predicted.
#[test]
fn smooth_ramps_take_next_to_nothing() {
    let (w, h) = (700, 500);
    let ramps = picture(w, h, |x, y| {
        [x * 255 / w, y * 255 / h, (x + y) * 255 / (w + h), 255].map(|v| v as u8)
    });
    for speed in PRESETS {
        let size = encode(w, h, &ramps, speed, 0).unwrap().len();
        assert!(size < 2000, "{speed:?}: {size} bytes");
        if let Some(tool) = tool("dwebp") {
            check(&tool, "ramps", w, h, &ramps, speed);
        }
    }
}

/// Quick estimates get the transforms of flat colours under a varying alpha wrong.
#[test]
fn slower_presets_choose_no_worse_transforms() {
    let (w, h) = (750u32, 500u32);
    let bars = picture(w, h, |x, y| {
        let bar = x / 125 + 1;
        let mut p = [0, 1, 2].map(|c| (bar >> c & 1) * 255).to_vec();
        if y.abs_diff(x / 3 + 10) < 5 {
            p = vec![x * 255 / w, 255 - x * 255 / w, y * 255 / h];
        }
        let wave = (y % 124).abs_diff(62) * 255 / 62;
        let alpha = if x < w / 2 { 255 } else { wave };
        [p[0], p[1], p[2], alpha].map(|v| v as u8)
    });
    let mut before = 3500;
    for speed in PRESETS {
        let size = encode(w, h, &bars, speed, 0).unwrap().len();
        assert!(size <= before, "{speed:?}: {size} bytes");
        before = size;
        if let Some(tool) = tool("dwebp") {
            check(&tool, "bars", w, h, &bars, speed);
        }
    }
}

/// An icon of few colours with softened edges, on an opaque or a clear ground.
fn icon(width: u32, height: u32, kind: usize, colours: u32, clear: bool, seed: u32) -> Vec<u8> {
    let mut random = Random(seed);
    let period = (random.next() % 40 + 17) as f32;
    let step = random.next() % 200 + 20;
    let discs: Vec<[f32; 3]> = (0..4)
        .map(|_| {
            let [x, y, r] = [width, height, height / 3].map(|n| (random.next() % n) as f32);
            [x, y, r + 5.0]
        })
        .collect();
    let steps = colours.min(5) as f32 - 1.0;
    // How much of a pixel is inside, by the distance to the edge.
    let soft = |inside: f32| ((inside + 0.5).clamp(0.0, 1.0) * steps) as u32;
    picture(width, height, |x, y| {
        let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
        let apart = |v: f32| (v % period - period / 2.0).abs();
        let c = match kind {
            0 => soft(2.0 - apart(fx)) + soft(2.0 - apart(fy)),
            1 => soft(period * 0.3 - apart(fx).hypot(apart(fy))),
            2 => x * colours / width,
            3 => y * colours / height + soft(2.0 - apart(fx)),
            _ => {
                let of = |(i, [cx, cy, r]): (usize, &[f32; 3])| {
                    soft(r - (fx - cx).hypot(fy - cy)) * (i as u32 * colours / 16 + 1)
                };
                discs.iter().enumerate().map(of).max().unwrap_or(0)
            }
        };
        let grey = (c % colours * step) as u8;
        let alpha = if clear && c == 0 { 0 } else { 255 };
        [grey, grey, if colours > 30 { !grey } else { grey }, alpha]
    })
}

/// A gradient without noise, which one predictor suits everywhere.
fn gradient(width: u32, height: u32, kind: usize, clear: bool, seed: u32) -> Vec<u8> {
    let mut random = Random(seed);
    let [a, b, c] = [0; 3].map(|_| (random.next() % 100) as f32 / 25.0 + 1.0);
    picture(width, height, |x, y| {
        let (fx, fy) = (x as f32 / width as f32, y as f32 / height as f32);
        let wave = |v: f32| 127.0 + 120.0 * v.sin();
        let ramp = |v: f32| v * 63.0;
        let far = (fx - 0.5).hypot(fy - 0.5);
        let [r, g, b] = match kind {
            0 => [ramp(fx * a), ramp(fy * b), ramp((fx + fy) * c / 2.0)],
            1 => [
                wave(fx * 5.0 * a),
                wave(fy * 4.0 * b),
                wave((fx + fy) * 3.0 * c),
            ],
            _ => [ramp(far * a), 255.0 - ramp(far * b), ramp(far * c)],
        };
        let alpha = if clear { 255 - y * 255 / height } else { 255 };
        [r as u8, g as u8, b as u8, alpha as u8]
    })
}

fn assert_no_larger(name: &str, width: u32, height: u32, rgba: &[u8]) -> [usize; 4] {
    let sizes = PRESETS.map(|speed| encode(width, height, rgba, speed, 0).unwrap().len());
    for pair in sizes.windows(2) {
        let most = (pair[0] + 8).max(pair[0] * 101 / 100);
        assert!(pair[1] <= most, "{width}x{height}, {name}: {sizes:?}");
    }
    sizes
}

/// Files of some hundred bytes, where fixed costs mislead the estimates.
#[test]
fn slower_presets_are_no_larger_on_icons() {
    let mut seed = 40;
    for (w, h) in [(64, 64), (300, 220), (640, 480)] {
        for kind in 0..5 {
            for (colours, clear) in [(2, false), (22, false), (60, true)] {
                seed += 1;
                let rgba = icon(w, h, kind, colours, clear, seed);
                assert_no_larger(&format!("icon {kind}, {colours}, {clear}"), w, h, &rgba);
            }
        }
    }
}

/// What is left of these by a predictor in each tile takes much more than by the same everywhere.
#[test]
fn clean_gradients_are_small() {
    let mut seed = 80;
    // About a third over what they take.
    for (w, h, most) in [
        (200, 150, [850, 1550, 5900]),
        (480, 270, [6200, 3700, 18600]),
    ] {
        for (kind, most) in most.into_iter().enumerate() {
            for clear in [false, true] {
                seed += 1;
                let rgba = gradient(w, h, kind, clear, seed);
                let sizes = assert_no_larger(&format!("gradient {kind}, {clear}"), w, h, &rgba);
                assert!(sizes[0] <= most, "{w}x{h}, gradient {kind}: {sizes:?}");
            }
        }
    }
}

/// Alpha that varies along an edge must not cost a bit for each opaque pixel.
#[test]
fn shadows_do_not_cost_all_the_other_pixels() {
    let (w, h) = (200, 160);
    let mut random = Random(3);
    let opaque = picture(w, h, |x, _| {
        let [r, g, b, _] = random.next().to_le_bytes();
        [r >> 4, (g >> 4) + (x / 2) as u8, b >> 4, 255]
    });
    let mut shadowed = opaque.clone();
    for (i, p) in shadowed.chunks_exact_mut(4).enumerate() {
        let x = i as u32 % w;
        if x < 8 {
            p[3] = (x * 30) as u8;
        }
    }
    for speed in PRESETS {
        let [plain, shadow] =
            [&opaque, &shadowed].map(|p| encode(w, h, p, speed, 0).unwrap().len());
        assert!(
            shadow < plain + (w * h / 16) as usize,
            "{speed:?}: {plain}, {shadow}"
        );
    }
}

/// Payload of a chunk of a WebP file.
fn chunk<'a>(file: &'a [u8], name: &[u8; 4]) -> &'a [u8] {
    let mut rest = &file[12..];
    loop {
        let size = u32::from_le_bytes(rest[4..8].try_into().unwrap()) as usize;
        if &rest[..4] == name {
            return &rest[8..8 + size];
        }
        rest = &rest[8 + size.next_multiple_of(2)..];
    }
}

#[test]
fn alpha_streams_decode() {
    let (Some(dwebp_tool), Some(cwebp)) = (tool("dwebp"), tool("cwebp")) else {
        return;
    };
    for (w, h) in [(1, 1), (7, 90), (250, 171)] {
        // A lossy file with some alpha, to take its picture and header.
        let (input, output) = (scratch("alpha-model.pam"), scratch("alpha-model.webp"));
        let mut pam =
            format!("P7\nWIDTH {w}\nHEIGHT {h}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n")
                .into_bytes();
        pam.extend(picture(w, h, |_, _| [90, 90, 90, 100]));
        std::fs::write(&input, pam).unwrap();
        let mut run = Command::new(&cwebp);
        run.arg("-quiet").arg(&input).arg("-o").arg(&output);
        assert!(run.status().unwrap().success());
        let model = std::fs::read(&output).unwrap();

        for source in [photo(w, h), graphic(w, h, 2), graphic(w, h, 90)] {
            let alpha: Vec<u8> = source.chunks_exact(4).map(|p| p[0]).collect();
            for speed in PRESETS {
                // Lossless compression, no filter.
                let mut alph = vec![1];
                alph.extend(encode_alpha(w, h, &alpha, speed, 0).unwrap());
                let file = riff::file(&[
                    (*b"VP8X", chunk(&model, b"VP8X")),
                    (*b"ALPH", &alph),
                    (*b"VP8 ", chunk(&model, b"VP8 ")),
                ])
                .unwrap();
                let decoded = dwebp(&dwebp_tool, "alpha", &file);
                let decoded: Vec<u8> = decoded.chunks_exact(4).map(|p| p[3]).collect();
                assert!(decoded == alpha, "{w}x{h}, {speed:?}: alpha differs");
            }
        }
    }
}

#[test]
fn bad_sizes_are_errors() {
    let speed = SpeedPreset::Medium;
    for (w, h, bytes) in [(0, 1, 0), (1, 0, 0), (2, 2, 15), (2, 2, 17), (2, 2, 0)] {
        let result = encode(w, h, &vec![0; bytes], speed, 0);
        assert!(matches!(result, Err(Error::InvalidInput(_))), "{w}x{h}");
        let result = encode_alpha(w, h, &vec![0; bytes], speed, 0);
        assert!(matches!(result, Err(Error::InvalidInput(_))), "{w}x{h}");
    }
    for (w, h) in [(16384, 1), (1, 16384), (u32::MAX, u32::MAX)] {
        let result = encode(w, h, &[0; 4], speed, 0);
        assert!(matches!(result, Err(Error::Unsupported(_))), "{w}x{h}");
        let result = encode_alpha(w, h, &[0; 4], speed, 0);
        assert!(matches!(result, Err(Error::Unsupported(_))), "{w}x{h}");
    }
}

#[test]
fn threads_do_not_change_the_output() {
    let (w, h) = (640, 300);
    for rgba in [photo(w, h), graphic(w, h, 40)] {
        let alpha: Vec<u8> = rgba.iter().step_by(4).copied().collect();
        for speed in PRESETS {
            let run = |threads| {
                (
                    encode(w, h, &rgba, speed, threads).unwrap(),
                    encode_alpha(w, h, &alpha, speed, threads).unwrap(),
                )
            };
            let one = run(1);
            for threads in [2, 0] {
                assert!(run(threads) == one, "{threads} threads, {speed:?}");
            }
        }
    }
}

/// A photo with a flat band and hidden pixels, or few colours that come back.
fn near_pictures(width: u32, height: u32) -> [Vec<u8>; 2] {
    let mut seed = 5u32;
    let mut noise = |n: u32| {
        seed = seed.wrapping_mul(0x915f_77f5).wrapping_add(1);
        (seed >> 24) % n
    };
    let mut pixels = |photo: bool| {
        let mut out = Vec::new();
        for i in 0..width * height {
            let (x, y) = (i % width, i / width);
            let v = if photo {
                (x + y) / 2 + noise(12)
            } else {
                x / 9 % 3 * 70 + noise(3)
            };
            let [r, g, b] = [v + 30, v, 255 - v].map(|v| v.min(255) as u8);
            let flat = (20..40).contains(&y);
            let alpha = if x < 9 { x as u8 * 25 } else { 255 };
            out.extend(if flat {
                [90, 80, 70, alpha]
            } else {
                [r, g, b, alpha]
            });
        }
        out
    };
    [pixels(true), pixels(false)]
}

#[test]
fn near_lossless_files_are_smaller_and_near() {
    let tool = tool("dwebp");
    let (w, h) = (150, 100);
    for rgba in near_pictures(w, h) {
        for speed in [SpeedPreset::Fast, SpeedPreset::Medium, SpeedPreset::Slow] {
            let config = Config::default().with_lossless(true).with_speed(speed);
            let exact = heifer_webp_enc::encode(w, h, &rgba, &config).unwrap();
            assert_eq!(
                heifer_webp_enc::encode(w, h, &rgba, &config.with_near_lossless(100)).unwrap(),
                exact
            );
            for (level, most) in [(80, 1), (60, 3), (40, 7), (0, 31)] {
                let config = config.with_near_lossless(level);
                let file = heifer_webp_enc::encode(w, h, &rgba, &config.with_threads(1)).unwrap();
                assert!(
                    file == heifer_webp_enc::encode(w, h, &rgba, &config).unwrap(),
                    "threads change the file"
                );
                let small = level > 40 || file.len() < exact.len() * 3 / 4;
                assert!(small, "{speed:?} {level}: {}", file.len());
                let Some(tool) = &tool else { continue };
                let decoded = dwebp(tool, "near", &file);
                for (i, (new, old)) in decoded.chunks(4).zip(rgba.chunks(4)).enumerate() {
                    assert_eq!(new[3], old[3], "alpha");
                    let (x, y) = (i as u32 % w, i as u32 / w);
                    let flat = (21..39).contains(&y) && (10..w - 1).contains(&x);
                    let most = if flat { 0 } else { most };
                    let near = new[..3]
                        .iter()
                        .zip(old)
                        .all(|(a, b)| a.abs_diff(*b) <= most);
                    assert!(
                        old[3] == 0 || near,
                        "{speed:?} {level}: {new:?} for {old:?}"
                    );
                }
            }
        }
    }
    let config = Config::default().with_near_lossless(101);
    assert!(matches!(
        heifer_webp_enc::encode(1, 1, &[0; 4], &config),
        Err(Error::InvalidInput(_))
    ));
}
