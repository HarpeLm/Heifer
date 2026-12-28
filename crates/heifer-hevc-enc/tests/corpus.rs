//! Encodes generated pictures of odd sizes and contents in every format, and checks the streams:
//! - they are those of `tests/corpus/encoded.tsv`, on every system and number of threads
//!   (`HEIFER_WRITE_CORPUS=1` writes that file again, after a change of the encoder);
//! - they decode to the source, or close to it;
//! - ffmpeg decodes the same samples, if `HEIFER_FFMPEG` gives its path.
//!
//! Sequences with P and B pictures get the same checks, but are not recorded, like random pictures
//! and sequences: `HEIFER_RANDOM="20000 7000"` takes 20000 of them, from seed 7000 on.
//!
//! Debug builds take one case in eleven: with ten, they would only see half of the presets.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use heifer_hevc_dec::SequenceDecoder;
use heifer_hevc_dec::decoder::{DecodeOptions, Frame, decode_picture};
use heifer_hevc_enc::encoder::ChromaFormat::{self, Chroma420, Chroma422, Chroma444, Monochrome};
use heifer_hevc_enc::encoder::SpeedPreset::{self, Fast, Fastest, Medium, Slow, Thorough};
use heifer_hevc_enc::encoder::{
    CodingOptions, EncoderConfig, Planes16, SequenceEncoder, encode_picture16_with,
};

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
const SPEEDS: [SpeedPreset; 5] = [Fastest, Fast, Medium, Slow, Thorough];
/// The QPs, and `None` for lossless.
const QPS: [Option<u8>; 6] = [Some(0), Some(14), Some(26), Some(38), Some(51), None];

#[derive(Clone, Copy)]
struct Case {
    /// An index in `CONTENTS`, or a seed above, for a random one in each square of the picture.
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

/// SplitMix64.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let z = (z ^ z >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ z >> 31) % n as u64) as usize
    }
}

/// The size of plane `c` of the source.
fn plane_size(case: &Case, c: u32) -> (usize, usize) {
    let (w, h) = case.size;
    match case.format {
        Monochrome if c > 0 => (0, 0),
        Chroma420 if c > 0 => (w.div_ceil(2), h.div_ceil(2)),
        Chroma422 if c > 0 => (w.div_ceil(2), h),
        _ => (w, h),
    }
}

/// The planes of picture `n`: the content moves from one to the next.
fn source(case: &Case, n: u32) -> [Vec<u16>; 3] {
    let mut seed = 1u32;
    [0, 1, 2].map(|c| {
        let (w, h) = plane_size(case, c);
        let sample = |i: usize| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let (x, y) = ((i % w) as u32 + 3 * n, (i / w) as u32 + n);
            let content = CONTENTS.get(case.content).unwrap_or_else(|| {
                let mut square =
                    Random(((case.content as u64) << 32) | u64::from(((y / 24) << 16) | (x / 24)));
                &CONTENTS[square.below(CONTENTS.len())]
            });
            (content.1(x, y, c, seed >> 16).min(0xFFFF) >> (16 - case.depth)) as u16
        };
        (0..w * h).map(sample).collect()
    })
}

impl Case {
    fn config(&self, threads: usize) -> EncoderConfig {
        let mut config = EncoderConfig::default();
        (config.qp, config.speed, config.threads) = (self.qp.unwrap_or(0), self.speed, threads);
        config
    }

    fn options(&self) -> CodingOptions {
        CodingOptions::new(self.format, self.qp.is_none())
    }

    fn planes<'a>(&self, planes: &'a [Vec<u16>; 3]) -> Planes16<'a> {
        Planes16 {
            y: &planes[0],
            chroma: (self.format != Monochrome).then_some((&planes[1], &planes[2])),
            bit_depth: self.depth,
        }
    }
}

/// The rows of the part that shows of plane `c`: chroma covers whole samples.
fn shown<'a>(case: &Case, frame: &'a Frame, c: usize) -> impl Iterator<Item = &'a [u16]> {
    let (across, down) = match case.format {
        Chroma420 => (2, 2),
        Chroma422 => (2, 1),
        _ => (1, 1),
    };
    let (w, h) = case.size;
    let (w, h) = (w.next_multiple_of(across), h.next_multiple_of(down));
    let (w, h) = if c > 0 {
        (w / across, h / down)
    } else {
        (w, h)
    };
    let rows = frame.planes[c].chunks(frame.widths[c] as usize).take(h);
    rows.map(move |row| &row[..w])
}

fn plane_count(case: &Case) -> usize {
    if case.format == Monochrome { 1 } else { 3 }
}

/// What is wrong with a decoded picture, coded with a QP up to `more` above that of the case.
fn compare(case: &Case, source: &[Vec<u16>; 3], frame: &Frame, more: u8) -> Result<(), String> {
    for (c, source) in source.iter().enumerate().take(plane_count(case)) {
        let width = plane_size(case, c as u32).0;
        let mut error = 0.0;
        for (row, source) in shown(case, frame, c).zip(source.chunks(width)) {
            for (a, b) in row.iter().zip(source) {
                error += f64::from(a.abs_diff(*b)).powi(2);
            }
        }
        let error = (error / source.len() as f64).sqrt() / f64::from(1 << (case.depth - 8));
        // Half the quantization step, and what the finest one rounds.
        let most = case.qp.map_or(0.0, |qp| {
            1.0 + 2f64.powf((f64::from(qp + more) + 8.0 - 4.0) / 6.0) / 2.0
        });
        if error > most {
            return Err(format!(
                "the error of plane {c} is {error:.1}, over {most:.1}"
            ));
        }
    }
    Ok(())
}

/// The planes as ffmpeg writes them.
fn raw(case: &Case, frame: &Frame) -> Vec<u8> {
    (0..plane_count(case))
        .flat_map(|c| shown(case, frame, c).flatten())
        .flat_map(|v| {
            v.to_le_bytes()
                .into_iter()
                .take(if case.depth > 8 { 2 } else { 1 })
        })
        .collect()
}

/// The line of a case, or what is wrong with it.
fn check(case: &Case, ffmpeg: Option<&str>) -> Result<String, String> {
    let ((w, h), source) = (case.size, source(case, 0));
    let encode = |threads| {
        let (planes, options, config) =
            (case.planes(&source), case.options(), case.config(threads));
        encode_picture16_with(w as u32, h as u32, planes, &options, &config)
            .map(|picture| picture.annex_b())
            .map_err(|e| e.to_string())
    };
    let stream = encode(1)?;
    if encode(5)? != stream {
        return Err("depends on the number of threads".into());
    }
    let frame = decode_picture(&stream, DecodeOptions::default()).map_err(|e| e.to_string())?;
    compare(case, &source, &frame, 0)?;
    if let Some(ffmpeg) = ffmpeg {
        if run(ffmpeg, &stream) != raw(case, &frame) {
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
            "-v",
            "error",
            "-f",
            "hevc",
            "-i",
            "-",
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
            "-",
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

/// Runs `check` on every case, on four threads.
fn check_all<C: Sync, T: Send>(cases: &[C], check: impl Fn(&C) -> T + Sync) -> Vec<T> {
    let (next, results) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(case) = cases.get(i) else { break };
                    let result = check(case);
                    results.lock().unwrap().push((i, result));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|r| r.0);
    results.into_iter().map(|r| r.1).collect()
}

fn name(case: &Case) -> String {
    let Case {
        size: (w, h),
        format,
        depth,
        speed,
        ..
    } = case;
    let qp = case.qp.map_or("lossless".into(), |qp| format!("QP {qp}"));
    let content = CONTENTS.get(case.content).map_or("mosaic", |c| c.0);
    format!("{content} {w}x{h} {format:?} {depth} bits {speed:?} {qp}")
}

#[test]
fn generated_pictures_encode_as_recorded() {
    let recorded = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus/encoded.tsv");
    let ffmpeg = std::env::var("HEIFER_FFMPEG").ok();
    let step = if cfg!(debug_assertions) { 11 } else { 1 };
    let cases: Vec<_> = cases().into_iter().step_by(step).collect();
    let results = check_all(&cases, |case| (name(case), check(case, ffmpeg.as_deref())));
    let (mut lines, mut report) = (Vec::new(), String::new());
    for (name, result) in results {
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

/// What is wrong with a sequence of 7 pictures.
fn check_sequence(
    case: &Case,
    b_frames: usize,
    interval: usize,
    ffmpeg: Option<&str>,
) -> Result<(), String> {
    let (w, h) = case.size;
    let sources: Vec<_> = (0..7).map(|n| source(case, n)).collect();
    let encode = |threads| {
        let (options, config) = (case.options(), case.config(threads));
        let mut encoder = SequenceEncoder::new(w as u32, h as u32, options, config, interval)
            .with_b_frames(b_frames);
        let mut pictures = Vec::new();
        for source in &sources {
            pictures.extend(encoder.push(case.planes(source))?);
        }
        pictures.extend(encoder.flush()?);
        Ok(pictures.iter().map(|p| p.picture.annex_b()).collect())
    };
    let encode = |threads| encode(threads).map_err(|e: heifer_hevc_enc::Error| e.to_string());
    let stream: Vec<Vec<u8>> = encode(1)?;
    if encode(5)? != stream {
        return Err("depends on the number of threads".into());
    }
    let mut decoder = SequenceDecoder::new(DecodeOptions::default());
    let mut frames = Vec::new();
    for picture in &stream {
        frames.extend(
            decoder
                .decode_in_display_order(picture)
                .map_err(|e| e.to_string())?,
        );
    }
    frames.extend(decoder.flush());
    if frames.len() != sources.len() {
        return Err(format!("{} pictures decoded", frames.len()));
    }
    for (n, (source, frame)) in sources.iter().zip(&frames).enumerate() {
        // P and B pictures have a higher QP, by up to 3.
        compare(case, source, frame, 3).map_err(|e| format!("picture {n}: {e}"))?;
    }
    if let Some(ffmpeg) = ffmpeg {
        let ours: Vec<u8> = frames.iter().flat_map(|frame| raw(case, frame)).collect();
        if run(ffmpeg, &stream.concat()) != ours {
            return Err("ffmpeg decodes other samples".into());
        }
    }
    Ok(())
}

#[test]
fn generated_sequences_decode() {
    const SIZES: [(usize, usize); 5] = [(70, 53), (64, 64), (33, 31), (130, 74), (8, 8)];
    let ffmpeg = std::env::var("HEIFER_FFMPEG").ok();
    let mut cases = Vec::new();
    for format in FORMATS {
        for (depth, qp) in [8, 10]
            .into_iter()
            .flat_map(|d| [Some(12), Some(28), Some(44), None].map(|qp| (d, qp)))
        {
            for speed in [Fast, Medium, Slow] {
                for b_frames in [0, 1, 2, 3] {
                    let i = cases.len();
                    let case = Case {
                        content: (i + i / 10) % CONTENTS.len(),
                        size: SIZES[(i + i / 7) % SIZES.len()],
                        format,
                        depth,
                        qp,
                        speed,
                    };
                    cases.push((case, b_frames, 2 + i / 3 % 7));
                }
            }
        }
    }
    let step = if cfg!(debug_assertions) { 7 } else { 1 };
    let cases: Vec<_> = cases.into_iter().step_by(step).collect();
    let results = check_all(&cases, |(case, b_frames, interval)| {
        check_sequence(case, *b_frames, *interval, ffmpeg.as_deref()).map_err(|e| {
            format!(
                "{}, {b_frames} B, a key picture every {interval}: {e}",
                name(case)
            )
        })
    });
    let wrong: Vec<_> = results.into_iter().filter_map(Result::err).collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
    println!("{} sequences", cases.len());
}

#[test]
fn random_pictures_and_sequences_decode() {
    let ffmpeg = std::env::var("HEIFER_FFMPEG").ok();
    let asked = std::env::var("HEIFER_RANDOM").unwrap_or_default();
    let mut asked = asked.split_whitespace().map(|n| n.parse().unwrap());
    let count = asked
        .next()
        .unwrap_or(if cfg!(debug_assertions) { 30 } else { 300 });
    let first = asked.next().unwrap_or(0);
    let seeds: Vec<u64> = (first..first + count).collect();
    let results = check_all(&seeds, |&seed| {
        let mut random = Random(seed);
        // One picture in four is a sequence, of smaller pictures.
        let sequence = random.below(4) == 0;
        let most = [20, 80, if sequence { 140 } else { 500 }][random.below(3)];
        let case = Case {
            content: match random.below(2 * CONTENTS.len()) {
                plain if plain < CONTENTS.len() => plain,
                _ => CONTENTS.len() + seed as usize,
            },
            size: (1 + random.below(most), 1 + random.below(most)),
            format: FORMATS[random.below(4)],
            depth: 8 + random.below(3) as u8,
            qp: Some(random.below(56) as u8).filter(|qp| *qp < 52),
            speed: SPEEDS[random.below(5)],
        };
        let result = if sequence {
            let (b_frames, interval) = (random.below(6), 1 + random.below(9));
            check_sequence(&case, b_frames, interval, ffmpeg.as_deref())
                .map_err(|e| format!("{b_frames} B, a key picture every {interval}: {e}"))
        } else {
            check(&case, ffmpeg.as_deref()).map(drop)
        };
        result.map_err(|e| format!("seed {seed}, {}: {e}", name(&case)))
    });
    let wrong: Vec<_> = results.into_iter().filter_map(Result::err).collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
    println!("{count} random pictures and sequences");
}
