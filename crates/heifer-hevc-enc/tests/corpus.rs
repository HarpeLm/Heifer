//! Encodes generated pictures of odd sizes and contents in every format, and checks the streams:
//! - they are those of `tests/corpus/encoded.tsv`, on every system and number of threads
//!   (`HEIFER_WRITE_CORPUS=1` writes that file again, after a change of the encoder);
//! - they decode to the source, or close to it;
//! - ffmpeg decodes the same samples, if `HEIFER_FFMPEG` gives its path.
//!
//! Debug builds take one case in ten.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use heifer_hevc_dec::decoder::{DecodeOptions, decode_picture};
use heifer_hevc_enc::encoder::ChromaFormat::{self, Chroma420, Chroma422, Chroma444, Monochrome};
use heifer_hevc_enc::encoder::SpeedPreset::{self, Fast, Fastest, Medium, Slow};
use heifer_hevc_enc::encoder::{CodingOptions, EncoderConfig, Planes16, encode_picture16_with};

/// What a sample of plane `c` shows, on 16 bits. `noise` is random.
type Content = fn(x: u32, y: u32, c: u32, noise: u32) -> u32;

const CONTENTS: [(&str, Content); 10] = [
    ("black", |_, _, c, _| if c == 0 { 0 } else { 0x8000 }),
    ("white", |_, _, c, _| if c == 0 { 0xFFFF } else { 0x8000 }),
    ("gradient", |x, y, c, _| {
        0x3000 + (x * (90 + 40 * c) + y * 130) % 0x9000
    }),
    ("noise", |_, _, _, noise| noise),
    (
        "extremes",
        |_, _, _, noise| if noise & 1 == 0 { 0 } else { 0xFFFF },
    ),
    ("checkerboard", |x, y, c, _| {
        if (x + y + c) % 2 == 0 { 0 } else { 0xFFFF }
    }),
    ("text", |x, y, c, _| {
        let ink = y % 13 < 9 && (x * 7 + y / 13 * 5) % 11 < 3 && (x / 3 + y / 2) % 3 != 0;
        if c > 0 {
            0x8000
        } else if ink {
            0x1000
        } else {
            0xF000
        }
    }),
    ("dots", |x, y, c, _| {
        if (x % 29, y % 31) == (5, 7) {
            0xFFFF
        } else {
            0x7000 + 0x800 * c
        }
    }),
    ("stripes", |x, _, c, _| {
        if x / 3 % 2 == 0 {
            0x2000 << c.min(1)
        } else {
            0xD000
        }
    }),
    // Smooth areas with some grain and an edge.
    ("photo", |x, y, c, noise| {
        let edge = if x * 3 > y * 2 + 40 { 0x5000 } else { 0 };
        0x2000 + edge / (c + 1) + x * 60 + y * 35 + noise % 0x600
    }),
];

/// Around the sizes of blocks, thin, and with several rows of tree blocks.
const SIZES: [(usize, usize); 26] = [
    (1, 1),
    (1, 2),
    (2, 1),
    (3, 3),
    (1, 200),
    (200, 1),
    (7, 9),
    (8, 8),
    (9, 7),
    (15, 16),
    (17, 16),
    (31, 33),
    (32, 32),
    (33, 31),
    (63, 65),
    (64, 64),
    (65, 63),
    (127, 5),
    (5, 129),
    (100, 76),
    (255, 257),
    (1025, 3),
    (3, 1025),
    (511, 65),
    (320, 240),
    (640, 416),
];

const FORMATS: [ChromaFormat; 4] = [Chroma420, Chroma422, Chroma444, Monochrome];
const SPEEDS: [SpeedPreset; 4] = [Fastest, Fast, Medium, Slow];
/// The QPs, and `None` for lossless.
const QPS: [Option<u8>; 6] = [Some(0), Some(14), Some(26), Some(38), Some(51), None];

#[derive(Clone, Copy)]
struct Case {
    content: usize,
    size: (usize, usize),
    format: ChromaFormat,
    depth: u8,
    qp: Option<u8>,
    speed: SpeedPreset,
}

/// Every content with every size, then every content with every setting.
fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for content in 0..CONTENTS.len() {
        for (i, size) in SIZES.into_iter().enumerate() {
            for (s, speed) in SPEEDS.into_iter().enumerate() {
                let turn = i + content + s;
                let (format, qp) = (FORMATS[turn % 4], QPS[(turn + i / 4) % 6]);
                let depth = if turn % 3 == 0 { 10 } else { 8 };
                cases.push(Case {
                    content,
                    size,
                    format,
                    depth,
                    qp,
                    speed,
                });
            }
        }
        for format in FORMATS {
            for (depth, qp) in [8, 10].into_iter().flat_map(|d| QPS.map(|qp| (d, qp))) {
                for speed in SPEEDS {
                    let size = (70, 53);
                    cases.push(Case {
                        content,
                        size,
                        format,
                        depth,
                        qp,
                        speed,
                    });
                }
            }
        }
    }
    cases
}

fn source(case: &Case) -> [Vec<u16>; 3] {
    let ((w, h), mut seed) = (case.size, 1u32);
    [0, 1, 2].map(|c| {
        let (w, h) = match case.format {
            Monochrome if c > 0 => (0, 0),
            Chroma420 if c > 0 => (w.div_ceil(2), h.div_ceil(2)),
            Chroma422 if c > 0 => (w.div_ceil(2), h),
            _ => (w, h),
        };
        let sample = |i: usize| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let (x, y) = ((i % w) as u32, (i / w) as u32);
            (CONTENTS[case.content].1(x, y, c, seed >> 16).min(0xFFFF) >> (16 - case.depth)) as u16
        };
        (0..w * h).map(sample).collect()
    })
}

/// The line of a case, or what is wrong with it.
fn check(case: &Case, ffmpeg: Option<&str>) -> Result<String, String> {
    let ((w, h), planes) = (case.size, source(case));
    let encode = |threads| {
        let mut config = EncoderConfig::default();
        (config.qp, config.speed, config.threads) = (case.qp.unwrap_or(0), case.speed, threads);
        let source = Planes16 {
            y: &planes[0],
            chroma: (case.format != Monochrome).then_some((&planes[1], &planes[2])),
            bit_depth: case.depth,
        };
        let options = CodingOptions::new(case.format, case.qp.is_none());
        encode_picture16_with(w as u32, h as u32, source, &options, &config)
            .map(|picture| picture.annex_b())
            .map_err(|e| e.to_string())
    };
    let stream = encode(1)?;
    if encode(5)? != stream {
        return Err("depends on the number of threads".into());
    }
    let frame = decode_picture(&stream, DecodeOptions::default()).map_err(|e| e.to_string())?;
    // The part that shows of each plane: chroma covers whole samples.
    let shown = |c: usize| {
        let (across, down) = match case.format {
            Chroma420 => (2, 2),
            Chroma422 => (2, 1),
            _ => (1, 1),
        };
        let (w, h) = (w.next_multiple_of(across), h.next_multiple_of(down));
        let (w, h) = if c > 0 {
            (w / across, h / down)
        } else {
            (w, h)
        };
        let rows = frame.planes[c].chunks(frame.widths[c] as usize).take(h);
        rows.map(move |row| &row[..w])
    };
    let count = if case.format == Monochrome { 1 } else { 3 };
    let mut error = 0.0;
    for (row, source) in shown(0).zip(planes[0].chunks(w)) {
        for (a, b) in row.iter().zip(source) {
            error += f64::from(a.abs_diff(*b)).powi(2);
        }
    }
    let error = (error / (w * h) as f64).sqrt() / f64::from(1 << (case.depth - 8));
    match case.qp {
        Some(qp) => {
            // Half the quantization step, and what the finest one rounds.
            let most = 1.0 + 2f64.powf((f64::from(qp) + 8.0 - 4.0) / 6.0) / 2.0;
            if error > most {
                return Err(format!("the error is {error:.1}, over {most:.1}"));
            }
        }
        None => {
            let exact = (0..count).all(|c| {
                let width = if c == 0 {
                    w
                } else {
                    shown(c).next().unwrap().len()
                };
                let mut source = planes[c].chunks(width);
                shown(c).zip(&mut source).all(|(a, b)| a[..width] == *b)
            });
            if !exact {
                return Err("lossless, but not exact".into());
            }
        }
    }
    if let Some(ffmpeg) = ffmpeg {
        let ours: Vec<u8> = (0..count)
            .flat_map(|c| shown(c).flatten())
            .flat_map(|v| {
                v.to_le_bytes()
                    .into_iter()
                    .take(if case.depth > 8 { 2 } else { 1 })
            })
            .collect();
        if run(ffmpeg, &stream) != ours {
            return Err("ffmpeg decodes other samples".into());
        }
    }
    let hash = stream.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    });
    Ok(format!("{}\t{hash:016x}", stream.len()))
}

/// The planes that ffmpeg decodes.
fn run(ffmpeg: &str, stream: &[u8]) -> Vec<u8> {
    let mut child = Command::new(ffmpeg)
        .args([
            "-v", "error", "-f", "hevc", "-i", "-", "-f", "rawvideo", "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    std::thread::scope(|s| {
        s.spawn(move || input.write_all(stream));
        child.wait_with_output().unwrap().stdout
    })
}

#[test]
fn generated_pictures_encode_as_recorded() {
    let recorded = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus/encoded.tsv");
    let ffmpeg = std::env::var("HEIFER_FFMPEG").ok();
    let step = if cfg!(debug_assertions) { 10 } else { 1 };
    let cases: Vec<_> = cases().into_iter().step_by(step).collect();
    let (next, results) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(case) = cases.get(i) else { break };
                    let Case {
                        size: (w, h),
                        format,
                        depth,
                        speed,
                        ..
                    } = case;
                    let qp = case.qp.map_or("lossless".into(), |qp| format!("QP {qp}"));
                    let content = CONTENTS[case.content].0;
                    let name = format!("{content} {w}x{h} {format:?} {depth} bits {speed:?} {qp}");
                    results
                        .lock()
                        .unwrap()
                        .push((i, name, check(case, ffmpeg.as_deref())));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|r| r.0);
    let (mut lines, mut report) = (Vec::new(), String::new());
    for (_, name, result) in results {
        match result {
            Ok(result) => lines.push(format!("{name}\t{result}")),
            Err(error) => writeln!(report, "{name}: {error}").unwrap(),
        }
    }
    assert!(report.is_empty(), "{report}");
    if std::env::var_os("HEIFER_WRITE_CORPUS").is_some() && step == 1 {
        std::fs::write(&recorded, lines.join("\n") + "\n").unwrap();
    }
    // Not in the published crate.
    if let Ok(recorded) = std::fs::read_to_string(recorded) {
        let recorded: HashSet<_> = recorded.lines().collect();
        let other: Vec<_> = lines
            .iter()
            .filter(|l| !recorded.contains(l.as_str()))
            .collect();
        assert!(other.is_empty(), "other streams than recorded: {other:#?}");
    }
    println!("{} pictures", lines.len());
}
