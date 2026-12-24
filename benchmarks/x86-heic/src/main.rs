//! Times heifer and its rivals in turn, in one process, on the same files.
//!
//! `x86-heic dec THREADS MS files.heic`: whole files to RGBA8.
//! `x86-heic raw THREADS MS files.h265`: one HEVC picture to planes, against FFmpeg.
//! `x86-heic enc THREADS MS files.ppm`: at the quality of each encoder closest to `Fast` at 60.
//!
//! `x86-heic time SPEED COUNT files.ppm`: the median ms of `COUNT` encodings at 60 on one thread.
//!
//! The first line of each file holds the times (ms, median) and the rest what proves that the
//! builds of heifer and FFmpeg give the same samples.
use std::{error::Error, hint::black_box, time::Instant};

unsafe extern "C" {
    fn lh_dec(data: *const u8, len: usize, threads: i32) -> i32;
    fn av_dec(data: *const u8, len: i32, threads: i32, sum: *mut u64) -> i32;
    fn versions();
}

type Run<'a> = (&'a str, Box<dyn FnMut() + 'a>);

/// The median time of each function, run in turn for `budget` ms and at least 5 times.
fn race(budget: f64, runs: &mut [Run<'_>]) -> Vec<f64> {
    runs.iter_mut().for_each(|(_, run)| run());
    let mut times = vec![vec![]; runs.len()];
    let start = Instant::now();
    while times[0].len() < 5 || start.elapsed().as_secs_f64() * 1e3 < budget {
        let round = times[0].len();
        for j in 0..runs.len() {
            let j = (j + round) % runs.len();
            let start = Instant::now();
            runs[j].1();
            times[j].push(start.elapsed().as_secs_f64() * 1e3);
        }
    }
    let median = |t: &mut Vec<f64>| {
        t.sort_by(f64::total_cmp);
        t[t.len() / 2]
    };
    times.iter_mut().map(median).collect()
}

fn fnv(samples: impl Iterator<Item = u64>) -> u64 {
    samples.fold(0xcbf29ce484222325, |h, s| {
        (h ^ s).wrapping_mul(0x100000001b3)
    })
}

fn row(mode: &str, file: &str, threads: usize, runs: &mut [Run<'_>], budget: f64, more: &str) {
    let times = race(budget, runs);
    let cells: Vec<_> = runs
        .iter()
        .zip(times)
        .map(|(r, t)| format!("{}={t:.3}", r.0))
        .collect();
    let name = file.rsplit('/').next().unwrap();
    println!("{mode}\t{name}\t{threads}\t{}\t{more}", cells.join("\t"));
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let sum: u64 = a
        .iter()
        .zip(b)
        .map(|(&a, &b)| u64::from(a.abs_diff(b)).pow(2))
        .sum();
    10.0 * (65025.0 * a.len() as f64 / sum.max(1) as f64).log10()
}

fn file_psnr(rgb: &[u8], file: &[u8]) -> f64 {
    let image = heifer::decode_rgba8(file, &heifer::Options::new()).unwrap();
    let decoded: Vec<u8> = image
        .data
        .chunks_exact(4)
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    psnr(rgb, &decoded)
}

/// The quality of `encode` closest to `target` dB, with the size and PSNR it gives.
fn closest(rgb: &[u8], target: f64, encode: &dyn Fn(u8) -> Vec<u8>) -> (u8, usize, f64) {
    let (mut low, mut high, mut best) = (1, 100, (0, 0, 0.0f64));
    while low <= high {
        let quality = (low + high) / 2;
        let file = encode(quality);
        let db = file_psnr(rgb, &file);
        if (db - target).abs() < (best.2 - target).abs() {
            best = (quality, file.len(), db);
        }
        if db < target {
            low = quality + 1;
        } else {
            high = quality - 1;
        }
    }
    best
}

/// The width, height and samples of a binary PPM, as FFmpeg writes it: "P6\nW H\n255\n" first.
fn ppm(file: &str) -> Result<(u32, u32, Vec<u8>), Box<dyn Error>> {
    let mut data = std::fs::read(file)?;
    let mut ends = data.iter().enumerate().filter(|(_, b)| **b == b'\n');
    let end = ends.nth(2).ok_or("no header")?.0;
    let head = std::str::from_utf8(&data[..end])?.to_owned();
    let mut size = head.split_whitespace().skip(1).map(str::parse::<u32>);
    let (w, h) = (size.next().ok_or("width")??, size.next().ok_or("height")??);
    Ok((w, h, data.split_off(end + 1)))
}

fn time(speed: &str, count: usize, files: &[String]) -> Result<(), Box<dyn Error>> {
    use heifer::EncodeSpeed::{Fast, Fastest, Medium, Slow};
    let speeds = [
        ("fastest", Fastest),
        ("fast", Fast),
        ("medium", Medium),
        ("slow", Slow),
    ];
    let speed = speeds.into_iter().find(|s| s.0 == speed).ok_or("speed")?.1;
    let options = heifer::EncodeOptions::new()
        .with_speed(speed)
        .with_quality(60)
        .with_max_threads(1);
    for file in files {
        let (w, h, rgb) = ppm(file)?;
        let mut times = vec![];
        let mut sum = 0;
        for _ in 0..count {
            let start = Instant::now();
            let out = heifer::encode_rgb8(w, h, &rgb, &options)?;
            times.push(start.elapsed().as_secs_f64() * 1e3);
            sum = fnv(out.iter().map(|&b| b.into()));
        }
        times.sort_by(f64::total_cmp);
        let name = file.rsplit('/').next().unwrap_or(file);
        println!(
            "time\t{}\t{name}\t{:.3}\t{:.3}\t{sum:016x}",
            std::env::args().nth(2).unwrap_or_default(),
            times[count / 2],
            times[0]
        );
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args[0] == "time" {
        return time(&args[1], args[2].parse()?, &args[3..]);
    }
    if args[0] == "versions" {
        unsafe { versions() };
        return Ok(());
    }
    let (threads, budget): (usize, f64) = (args[1].parse()?, args[2].parse()?);
    for file in &args[3..] {
        let mut data = std::fs::read(file)?;
        match args[0].as_str() {
            "dec" => {
                let options = heifer::Options::new().with_max_threads(threads);
                let rival = heic_rs::DecodeOptions {
                    layout: heic_rs::PixelLayout::Rgba8,
                    ..Default::default()
                };
                let image = heifer::decode_rgba8(&data, &options)?;
                let sum = fnv(image.data.iter().map(|&s| s.into()));
                let mut runs: Vec<Run<'_>> = vec![(
                    "heifer",
                    Box::new(|| drop(black_box(heifer::decode_rgba8(&data, &options)))),
                )];
                if heic_rs::decode(&data, &rival).is_ok() {
                    let run = || drop(black_box(heic_rs::decode(&data, &rival)));
                    runs.push(("heic-rs", Box::new(run)));
                }
                if unsafe { lh_dec(data.as_ptr(), data.len(), threads as i32) } > 0 {
                    let run = || {
                        unsafe { lh_dec(data.as_ptr(), data.len(), threads as i32) };
                    };
                    runs.push(("libheif", Box::new(run)));
                }
                row(
                    "dec",
                    file,
                    threads,
                    &mut runs,
                    budget,
                    &format!("{sum:016x}"),
                );
            }
            "raw" => {
                let len = data.len();
                data.resize(len + 64, 0);
                let options = heifer_hevc_dec::DecodeOptions::new().with_max_threads(threads);
                let decode = || heifer_hevc_dec::decode_picture(&data[..len], options);
                let sum = fnv(decode()?.planes[0].iter().map(|&s| s.into()));
                let ffmpeg =
                    |sum| unsafe { av_dec(data.as_ptr(), len as i32, threads as i32, sum) };
                let mut theirs = 0;
                let width = ffmpeg(&mut theirs);
                let more = if sum == theirs {
                    "luma same"
                } else {
                    "luma DIFFERENT"
                };
                let mut runs: [Run<'_>; 2] = [
                    ("heifer", Box::new(|| drop(black_box(decode())))),
                    (
                        "ffmpeg",
                        Box::new(|| assert_eq!(ffmpeg(std::ptr::null_mut()), width)),
                    ),
                ];
                row(
                    "raw",
                    file,
                    threads,
                    &mut runs,
                    budget,
                    &format!("{more} {sum:016x}"),
                );
            }
            "enc" => {
                // Binary PPM, as FFmpeg writes it: "P6\nW H\n255\n", then the samples.
                let end = data
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| **b == b'\n')
                    .nth(2)
                    .unwrap()
                    .0;
                let head = std::str::from_utf8(&data[..end])?.to_owned();
                let mut size = head
                    .split_whitespace()
                    .skip(1)
                    .map(|n| n.parse::<u32>().unwrap());
                let (w, h) = (size.next().unwrap(), size.next().unwrap());
                let rgb = data.split_off(end + 1);
                let picture = heic_rs::Image {
                    data: rgb.clone(),
                    width: w,
                    height: h,
                    layout: heic_rs::PixelLayout::Rgb8,
                };
                use heifer::EncodeSpeed::{Fast, Fastest, Medium};
                let mine = |speed, quality| {
                    let options = heifer::EncodeOptions::new().with_speed(speed);
                    let options = options.with_quality(quality).with_max_threads(threads);
                    heifer::encode_rgb8(w, h, &rgb, &options).unwrap()
                };
                let theirs =
                    |q: u8| heic_rs::encode(&picture, &heic_rs::EncodeOptions::lossy(q)).unwrap();
                let encoders: [(&str, Box<dyn Fn(u8) -> Vec<u8>>); 4] = [
                    ("fastest", Box::new(|q| mine(Fastest, q))),
                    ("fast", Box::new(|q| mine(Fast, q))),
                    ("medium", Box::new(|q| mine(Medium, q))),
                    ("heic-rs", Box::new(theirs)),
                ];
                let target = file_psnr(&rgb, &mine(Fast, 60));
                let mut more = String::new();
                let mut runs: Vec<Run<'_>> = vec![];
                for (name, encode) in &encoders {
                    let (quality, bytes, db) = closest(&rgb, target, encode);
                    let sum = fnv(encode(quality).iter().map(|&b| b.into()));
                    more += &format!("{name}:{bytes}B,{db:.2}dB,q{quality},{sum:016x} ");
                    runs.push((name, Box::new(move || drop(black_box(encode(quality))))));
                }
                row("enc", file, threads, &mut runs, budget, &more);
            }
            _ => return Err("dec|raw|enc|versions".into()),
        }
    }
    Ok(())
}
