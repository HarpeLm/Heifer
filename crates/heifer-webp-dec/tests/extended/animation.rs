//! Animations, against a direct transcription of the rules and against the files of `img2webp`.

use std::process::Command;
use std::sync::{Arc, Mutex};

use heifer_core::DecodeControl;
use heifer_webp_dec::animation::{AnimationFrame, frames};
use heifer_webp_dec::container::WebpFile;
use heifer_webp_dec::{Error, decode, decode_with_threads};

use crate::lossy_support::Rng;
use crate::{
    MAX_PIXELS, chunk, damage, damaged_files, extended, fnv, installed, lossless, lossy,
    random_alpha, temp_dir, write_pam,
};

const ANIMATED: u8 = 0x02;

/// A frame of a test animation.
#[derive(Clone)]
struct Shot {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    blend: bool,
    dispose: bool,
    /// Whether the data announce transparency.
    alpha: bool,
    /// The image chunk, after an `ALPH` one if there is one.
    data: Vec<u8>,
}

impl Shot {
    /// A lossless frame that covers the canvas from its top left.
    fn new(width: u32, height: u32, pixels: &[[u8; 4]]) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
            blend: true,
            dispose: false,
            alpha: true,
            data: lossless(width, height, true, pixels),
        }
    }

    fn chunk(&self, duration_ms: u32) -> Vec<u8> {
        let mut data = Vec::new();
        for value in [
            self.x / 2,
            self.y / 2,
            self.width - 1,
            self.height - 1,
            duration_ms,
        ] {
            data.extend(&value.to_le_bytes()[..3]);
        }
        data.push(u8::from(self.dispose) | u8::from(!self.blend) << 1);
        data.extend(&self.data);
        chunk(b"ANMF", &data)
    }

    fn pixels(&self) -> Vec<u8> {
        let still = extended(0, self.width, self.height, std::slice::from_ref(&self.data));
        decode(&still, MAX_PIXELS).unwrap().rgba
    }
}

/// Frame `i` lasts `10 * i` milliseconds.
fn animation(width: u32, height: u32, shots: &[Shot]) -> Vec<u8> {
    let mut chunks = vec![chunk(b"ANIM", &[10, 20, 30, 255, 3, 0])];
    chunks.extend((0..).zip(shots).map(|(i, shot)| shot.chunk(10 * i)));
    extended(ANIMATED, width, height, &chunks)
}

fn random_animation(seed: u64) -> (u32, u32, Vec<Shot>) {
    let rng = &mut Rng::new(seed);
    // Some are large enough for several threads.
    let limit = if seed % 10 == 0 { 400 } else { 50 };
    let (width, height) = (1 + rng.below(limit), 1 + rng.below(limit));
    let count = 1 + rng.below(9);
    let transparent = rng.below(100);
    let shots = (0..count).map(|_| {
        let (mut x, mut y, mut w, mut h) = (0, 0, width, height);
        if rng.chance(70) {
            (x, y) = (rng.below(width) & !1, rng.below(height) & !1);
            (w, h) = (1 + rng.below(width - x), 1 + rng.below(height - y));
        }
        let is_lossy = rng.chance(40);
        let alpha = rng.chance(60);
        let data = if is_lossy {
            let mut data = Vec::new();
            if alpha {
                data = random_alpha(rng, w, h);
            }
            [data, lossy(rng, w, h)].concat()
        } else {
            let pixels: Vec<[u8; 4]> = (0..w * h)
                .map(|_| {
                    let mut pixel = rng.next().to_le_bytes();
                    if !rng.chance(transparent) {
                        pixel[3] = [0, 255][usize::from(rng.chance(50))];
                    }
                    pixel
                })
                .collect();
            // Independent of the pixels: the header can be wrong.
            lossless(w, h, alpha, &pixels)
        };
        Shot {
            x,
            y,
            width: w,
            height: h,
            blend: rng.chance(70),
            dispose: rng.chance(40),
            alpha,
            data,
        }
    });
    (width, height, shots.collect())
}

/// The composed frames, by the rules of libwebp's `WebPAnimDecoder`, one pixel at a time.
fn reference(width: u32, height: u32, shots: &[Shot]) -> Vec<Vec<u8>> {
    let covers = |shot: &Shot| (shot.width, shot.height) == (width, height);
    let inside = |shot: &Shot, x: u32, y: u32| {
        (shot.x..shot.x + shot.width).contains(&x) && (shot.y..shot.y + shot.height).contains(&y)
    };
    let mut canvas = vec![[0u8; 4]; (width * height) as usize];
    let mut last: Option<&Shot> = None;
    let mut last_is_key = false;
    let mut out = Vec::new();
    for shot in shots {
        let key = match last {
            None => true,
            Some(last) => {
                (covers(shot) && (!shot.alpha || !shot.blend))
                    || (last.dispose && (covers(last) || last_is_key))
            }
        };
        if key {
            canvas.fill([0; 4]);
        }
        let disposed = last.filter(|last| last.dispose);
        let pixels = shot.pixels();
        for (i, new) in (0..).zip(pixels.chunks(4)) {
            let (x, y) = (shot.x + i % shot.width, shot.y + i / shot.width);
            let pixel = &mut canvas[(y * width + x) as usize];
            let raw = key || !shot.blend || disposed.is_some_and(|last| inside(last, x, y));
            if raw || new[3] == 255 {
                pixel.copy_from_slice(new);
            } else if new[3] != 0 {
                let alpha = u64::from(new[3]);
                let kept = u64::from(pixel[3]) * (256 - alpha) / 256;
                let scale = (1 << 24) / (alpha + kept);
                for c in 0..3 {
                    let sum = u64::from(new[c]) * alpha + u64::from(pixel[c]) * kept;
                    pixel[c] = (sum * scale / (1 << 24)) as u8;
                }
                pixel[3] = (alpha + kept) as u8;
            }
        }
        out.push(canvas.as_flattened().to_vec());
        if shot.dispose {
            for (i, pixel) in (0..).zip(&mut canvas) {
                if inside(shot, i % width, i / width) {
                    *pixel = [0; 4];
                }
            }
        }
        (last, last_is_key) = (Some(shot), key);
    }
    out
}

fn decode_frames(file: &[u8], threads: usize) -> Vec<Result<AnimationFrame, Error>> {
    let file = WebpFile::parse(file).unwrap();
    let frames = frames(&file, MAX_PIXELS, threads, &DecodeControl::new()).unwrap();
    frames.collect()
}

/// Checks the frames on one thread and on several, and returns them.
fn check(width: u32, height: u32, shots: &[Shot]) -> Vec<Vec<u8>> {
    let file = animation(width, height, shots);
    let expected = reference(width, height, shots);
    for threads in [1, 2, 7] {
        let frames = decode_frames(&file, threads);
        assert_eq!(frames.len(), expected.len());
        for (i, (frame, expected)) in frames.into_iter().zip(&expected).enumerate() {
            let frame = frame.unwrap();
            assert_eq!(frame.duration_ms as usize, 10 * i);
            assert!(frame.rgba == *expected, "frame {i}, {threads} threads");
        }
    }
    // The still image is the first frame, and says when something is transparent.
    let still = decode_with_threads(&file, MAX_PIXELS, 2).unwrap();
    assert!(still.rgba == expected[0]);
    let announced = shots.iter().any(|shot| shot.alpha);
    let bare = expected
        .iter()
        .flat_map(|frame| frame.chunks(4))
        .any(|px| px == [0; 4]);
    if !announced
        && shots
            .iter()
            .all(|shot| shot.pixels().chunks(4).all(|px| px[3] == 255))
    {
        assert_eq!(still.has_alpha, bare);
    }
    expected
}

/// Every feature at random. The hash is that of the frames checked with `WebPAnimDecoder` of
/// libwebp 1.6.
#[test]
fn random_animations() {
    let mut hash = 0xCBF2_9CE4_8422_2325;
    for seed in 0..150 {
        let (width, height, shots) = random_animation(seed);
        for frame in check(width, height, &shots) {
            hash = fnv(hash, &frame);
        }
    }
    assert_eq!(hash, 0x1238_2b03_2206_f063, "{hash:#x}");
}

/// A frame with every alpha over one with every alpha, in every combination.
fn every_alpha(dispose: bool) -> Vec<Shot> {
    let mut rng = Rng::new(3);
    let mut pixels = |alpha: fn(u32, u32) -> u32, height: u32| -> Vec<[u8; 4]> {
        (0..256 * height)
            .map(|i| {
                let [r, g, b, _] = rng.next().to_le_bytes();
                [r, g, b, alpha(i % 256, i / 256) as u8]
            })
            .collect()
    };
    let below = pixels(|x, _| x, 256);
    let small = pixels(|x, y| x ^ y, 90);
    let above = pixels(|_, y| y, 256);
    let mut shots = vec![
        Shot::new(256, 256, &below),
        // Its disposal leaves a hole in the first frame.
        Shot::new(256, 90, &small),
        Shot::new(256, 256, &above),
    ];
    shots[1].dispose = dispose;
    shots
}

#[test]
fn blending_every_alpha() {
    for (dispose, expected) in [
        (false, 0x15a2_4daf_1ee7_ca02),
        (true, 0xe228_9a76_88d5_043f),
    ] {
        let frames = check(256, 256, &every_alpha(dispose));
        let hash = fnv(0xCBF2_9CE4_8422_2325, frames.last().unwrap());
        assert_eq!(hash, expected, "{hash:#x}");
    }
}

/// `img2webp` splits the changes between frames in rectangles, blended or not: composing them must
/// give the frames it was given.
#[test]
fn img2webp_files_give_the_frames_back() {
    if !installed(&["img2webp"]) {
        return;
    }
    let dir = temp_dir("animation_img2webp");
    let (width, height) = (180u32, 140);
    // Opaque shapes that move on a gradient, or on nothing.
    for (round, transparent) in [false, true].into_iter().enumerate() {
        let images: Vec<Vec<[u8; 4]>> = (0..12u32)
            .map(|time| {
                (0..width * height)
                    .map(|i| {
                        let (x, y) = (i % width, i / width);
                        let (dx, dy) = (x.abs_diff(20 + 11 * time), y.abs_diff(100 - 5 * time));
                        if dx * dx + dy * dy < 600 {
                            [250, (x * 3) as u8, (10 * time) as u8, 255]
                        } else if transparent {
                            [0; 4]
                        } else {
                            [x as u8, y as u8, (x + y) as u8, 255]
                        }
                    })
                    .collect()
            })
            .collect();
        let mut command = Command::new("img2webp");
        command.args(["-loop", "0", "-lossless", "-d", "40", "-min_size"]);
        for (i, image) in images.iter().enumerate() {
            let path = dir.join(format!("{i}.pam"));
            write_pam(&path, width, height, image);
            command.arg(path);
        }
        let out = dir.join(format!("{round}.webp"));
        let output = command.arg("-o").arg(&out).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let frames = decode_frames(&std::fs::read(&out).unwrap(), 0);
        assert_eq!(frames.len(), images.len());
        for (i, (frame, image)) in frames.into_iter().zip(&images).enumerate() {
            let mut frame = frame.unwrap();
            assert_eq!(frame.duration_ms, 40);
            // The encoder may change the colour of transparent pixels.
            for pixel in frame.rgba.chunks_mut(4).filter(|pixel| pixel[3] == 0) {
                pixel.fill(0);
            }
            assert!(frame.rgba == image.as_flattened(), "frame {i}");
        }
    }
}

/// The frames before a damaged one come out, then the error, then nothing.
#[test]
fn an_error_ends_the_animation() {
    let pixels = vec![[1, 2, 3, 255]; 300 * 300];
    let mut shots = vec![Shot::new(300, 300, &pixels); 12];
    let cut = shots[8].data.len() / 2;
    shots[8].data = chunk(b"VP8L", &shots[8].data[8..cut]);
    let file = animation(300, 300, &shots);
    for threads in [1, 2, 5] {
        let frames = decode_frames(&file, threads);
        assert_eq!(frames.len(), 9, "{threads} threads");
        assert!(frames[..8].iter().all(Result::is_ok));
        assert_eq!(frames[8], Err(Error::UnexpectedEof));
    }
}

#[test]
fn threads_do_not_change_errors() {
    let animations: Vec<_> = (0..400)
        .step_by(10)
        .map(random_animation)
        .filter(|(_, _, shots)| {
            // Enough pixels for more than one thread.
            shots.len() > 1 && shots.iter().map(|s| s.width * s.height).sum::<u32>() > 1 << 16
        })
        .collect();
    assert!(animations.len() > 5, "{}", animations.len());
    let rng = &mut Rng::new(80);
    let mut refused = 0;
    for i in 0..200 {
        let (width, height, mut shots) = animations[i % animations.len()].clone();
        // Cut the image of one or two frames, after its header.
        for _ in 0..2 {
            let shot = rng.below(shots.len() as u32) as usize;
            let data = &mut shots[shot].data;
            let size = |at: usize| u32::from_le_bytes(data[at + 4..at + 8].try_into().unwrap());
            let at = match &data[..4] {
                b"ALPH" => 8 + size(0).next_multiple_of(2) as usize,
                _ => 0,
            };
            let left = 10 + rng.below(size(at) - 10) as usize;
            let cut = chunk(
                &data[at..at + 4].try_into().unwrap(),
                &data[at + 8..][..left],
            );
            data.truncate(at);
            data.extend(cut);
        }
        let file = animation(width, height, &shots);
        let frames = decode_frames(&file, 1);
        assert!(frames == decode_frames(&file, 4), "file {i}");
        assert!(frames.iter().rev().skip(1).all(Result::is_ok));
        refused += u32::from(frames.iter().any(Result::is_err));
    }
    assert!(refused > 100, "{refused}");
}

#[test]
fn control_cancels_and_reports() {
    let pixels = vec![[1, 2, 3, 255]; 300 * 300];
    let file = animation(300, 300, &vec![Shot::new(300, 300, &pixels); 12]);
    let file = WebpFile::parse(&file).unwrap();
    for threads in [1, 4] {
        let reports = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&reports);
        let control = DecodeControl::new()
            .with_progress(move |p| log.lock().unwrap().push((p.completed, p.total)));
        let mut frames = frames(&file, MAX_PIXELS, threads, &control).unwrap();
        assert_eq!(frames.size_hint(), (1, Some(12)));
        assert_eq!(frames.by_ref().take(3).filter(Result::is_ok).count(), 3);
        control.cancel();
        assert_eq!(frames.next(), Some(Err(Error::Cancelled)));
        assert_eq!(frames.next(), None);
        assert_eq!(*reports.lock().unwrap(), [(1, 12), (2, 12), (3, 12)]);
    }
}

#[test]
fn the_canvas_is_checked_first() {
    let pixel = Shot::new(1, 1, &[[9; 4]]);
    // The largest canvas of the format, or almost.
    let file = animation(1 << 16, (1 << 16) - 1, std::slice::from_ref(&pixel));
    let file = WebpFile::parse(&file).unwrap();
    let control = DecodeControl::new();
    let refused = |max_pixels| frames(&file, max_pixels, 0, &control).err();
    assert_eq!(refused(MAX_PIXELS), Some(Error::TooLarge));
    // Nothing is allocated for the canvas before the first frame.
    assert_eq!(refused(u64::MAX), None);
    let file = animation(2, 2, &[pixel]);
    assert_eq!(decode(&file, 3), Err(Error::TooLarge));
    assert_eq!(
        decode(&file, 4).unwrap().rgba,
        [[9; 4], [0; 4], [0; 4], [0; 4]].concat()
    );
}

#[test]
fn damaged_files_do_not_panic() {
    let files: Vec<_> = (0..60)
        .map(|seed| random_animation(seed + 1000))
        .map(|(width, height, shots)| animation(width, height, &shots))
        .filter(|file| file.len() < 60_000)
        .collect();
    let rng = &mut Rng::new(78);
    let mut decoded = 0;
    let count = damaged_files();
    for i in 0..count {
        let bad = damage(rng, &files[i as usize % files.len()]);
        let threads = 1 + usize::from(i % 8 == 0);
        if let Ok(file) = WebpFile::parse(&bad)
            && let Ok(mut frames) = frames(&file, 5000, threads, &DecodeControl::new())
        {
            decoded += u64::from(frames.all(|frame| frame.is_ok()));
        }
    }
    assert!(decoded > count / 10 && decoded < count, "{decoded}");
}
