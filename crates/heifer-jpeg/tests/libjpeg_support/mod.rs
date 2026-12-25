//! What the comparisons with libjpeg-turbo and the checks of the standard share.

// Each test file uses its own part of these.
#![allow(dead_code)]

pub mod builder;
pub mod strict;

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use heifer_jpeg::Samples;

/// Whether a program is there. Without it, the tests that need it say so and pass.
pub fn has(tool: &str) -> bool {
    let found = Command::new(tool).arg("-version").output().is_ok();
    if !found {
        eprintln!("skipped: {tool} is missing");
    }
    found
}

/// Runs a program on `input`, and gives its output, or its messages if it fails or has any.
pub fn run(tool: &str, args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = Command::new(tool)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the program starts");
    let mut stdin = child.stdin.take().unwrap();
    let output = std::thread::scope(|scope| {
        // Not every program reads all of its input before it writes. One that fails reads less.
        scope.spawn(move || {
            let _ = stdin.write_all(input);
        });
        child.wait_with_output().unwrap()
    });
    if output.status.success() && output.stderr.is_empty() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

/// The file that `cjpeg` makes of a picture. It warns about tables with 16-bit steps.
pub fn cjpeg(args: &[&str], source: &Samples) -> Result<Vec<u8>, String> {
    let result = run("cjpeg", args, &to_pnm(source));
    let Err(problem) = result else { return result };
    if !problem.contains("too coarse for baseline") {
        return Err(format!("cjpeg: {problem}"));
    }
    let file = Temp::new(b"");
    let status = Command::new("cjpeg")
        .args(args)
        .args(["-outfile", file.path(), Temp::new(&to_pnm(source)).path()])
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    Ok(std::fs::read(&file.0).unwrap())
}

/// A file with a name of its own in the temporary directory, removed at the end.
pub struct Temp(pub PathBuf);

impl Temp {
    pub fn new(content: &[u8]) -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let id = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("heifer-jpeg-{}-{id}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, content).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Content {
    Flat,
    Noise,
    /// Smooth shades, texture and hard edges.
    Photo,
    /// Pixels of the eight purest colours, for the largest coefficients.
    Extreme,
}

pub const CONTENTS: [Content; 4] = [
    Content::Photo,
    Content::Noise,
    Content::Extreme,
    Content::Flat,
];

/// A picture of 1 or 3 channels, always the same.
pub fn picture(width: u32, height: u32, channels: u8, content: Content) -> Samples {
    let mut seed = 0x1234_5678u32 ^ width << 16 ^ height;
    let mut data = Vec::new();
    for y in 0..height {
        for x in 0..width {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = [seed >> 24, seed >> 16 & 255, seed >> 8 & 255];
            let rgb = match content {
                Content::Flat => [200, 30, 90],
                Content::Noise => noise,
                Content::Extreme => noise.map(|value| (value >> 7) * 255),
                Content::Photo => {
                    let wave = (x as f32 / 9.0).sin() * (y as f32 / 13.0).cos() * 50.0;
                    let edge = if (x / 23 + y / 17) % 3 == 0 { 60 } else { 0 };
                    let grain = (noise[0] as i32 >> 4) * i32::from(x % 64 > 40);
                    let v = 90 + wave as i32 + edge + grain + (y as i32 / 4) % 40;
                    let red = 255 - v / 2 - (x as i32 * 3) % 97;
                    [red, v, 220 - v].map(|v| v.clamp(0, 255) as u32)
                }
            };
            data.extend(rgb.iter().take(channels.into()).map(|&value| value as u8));
        }
    }
    Samples::new(width, height, channels, data)
}

/// The picture as a PGM or PPM file.
pub fn to_pnm(samples: &Samples) -> Vec<u8> {
    let kind = if samples.channels == 1 { 5 } else { 6 };
    let mut out = format!("P{kind}\n{} {}\n255\n", samples.width, samples.height).into_bytes();
    out.extend(&samples.data);
    out
}

/// Reads a PGM or PPM file as djpeg writes them, without comments.
pub fn from_pnm(data: &[u8]) -> Samples {
    let mut at = 0;
    let mut word = || {
        let length = data[at..].iter().position(u8::is_ascii_whitespace).unwrap();
        let word = std::str::from_utf8(&data[at..at + length]).unwrap();
        at += length + 1;
        word
    };
    let channels = match word() {
        "P5" => 1,
        "P6" => 3,
        other => panic!("not a PGM or PPM file: {other}"),
    };
    let [width, height, max] = [word(), word(), word()].map(|word| word.parse::<u32>().unwrap());
    assert_eq!(max, 255);
    let samples = Samples::new(width, height, channels, data[at..].to_vec());
    let count = width as usize * height as usize * usize::from(channels);
    assert_eq!(samples.data.len(), count);
    samples
}

/// The largest difference between samples and how many differ, or `None` if they are the same.
pub fn difference(ours: &Samples, theirs: &Samples) -> Option<String> {
    let shape = |s: &Samples| (s.width, s.height, s.channels, s.data.len());
    if shape(ours) != shape(theirs) {
        return Some(format!("shape {:?}, not {:?}", shape(ours), shape(theirs)));
    }
    let mut differ = (ours.data.iter().zip(&theirs.data).enumerate())
        .filter(|(_, (a, b))| a != b)
        .map(|(at, (a, b))| (at, a.abs_diff(*b)))
        .peekable();
    let &(first, _) = differ.peek()?;
    let (count, most) = differ.fold((0, 0), |(count, most), (_, d)| (count + 1, d.max(most)));
    let channels = usize::from(ours.channels);
    let (x, y) = (
        first / channels % ours.width as usize,
        first / channels / ours.width as usize,
    );
    Some(format!(
        "{count} of {} samples differ, by {most} at most, first in channel {} of pixel ({x}, {y})",
        ours.data.len(),
        first % channels,
    ))
}

/// Peak signal-to-noise ratio in dB.
pub fn psnr(a: &Samples, b: &Samples) -> f64 {
    assert_eq!(a.data.len(), b.data.len());
    let square = |(a, b): (&u8, &u8)| f64::from(a.abs_diff(*b)).powi(2);
    let sum: f64 = a.data.iter().zip(&b.data).map(square).sum();
    10.0 * (255.0f64.powi(2) * a.data.len() as f64 / sum).log10()
}

/// Calls `check` on every case, on all cores, and fails with the first few problems and their
/// number.
pub fn check_all<T: Sync>(cases: &[T], check: impl Fn(&T) -> Result<(), String> + Sync) {
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let mut problems: Vec<(usize, String)> = std::thread::scope(|scope| {
        let work = || {
            let mut problems = Vec::new();
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(case) = cases.get(index) else {
                    return problems;
                };
                if let Err(problem) = check(case) {
                    problems.push((index, problem));
                }
            }
        };
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        (workers.into_iter())
            .flat_map(|worker| worker.join().expect("no panic"))
            .collect()
    });
    problems.sort();
    // The number of cases says that a loop did not end up empty.
    assert!(!cases.is_empty());
    let shown: Vec<_> = (problems.iter().take(12))
        .map(|(_, problem)| problem.as_str())
        .collect();
    assert!(
        problems.is_empty(),
        "{} of {} cases fail:\n{}",
        problems.len(),
        cases.len(),
        shown.join("\n")
    );
    eprintln!("{} cases", cases.len());
}
