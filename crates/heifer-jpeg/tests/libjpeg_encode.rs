//! The files of the encoder in other decoders: `djpeg` must open them without a warning and give
//! the samples of our decoder; ffmpeg, which has a decoder of its own, and the reader of
//! `libjpeg_support/strict.rs`, written from the standard, must agree with them. Skipped when the
//! programs are missing.
//!
//! For every size up to 40x40, then larger pictures, about a minute with 4 cores:
//! `cargo test --release -p heifer-jpeg --test libjpeg_encode every_size -- --ignored`
//!
//! For sizes and PSNR beside those of `cjpeg`, on pictures made here and on the PPM files of a
//! directory if `HEIFER_JPEG_PHOTOS` names one:
//! `cargo test --release -p heifer-jpeg --test libjpeg_encode table -- --ignored --nocapture`

mod libjpeg_support;

use heifer_jpeg::{ChromaSampling, EncodeOptions, Samples, decode_samples, encode_samples};
use libjpeg_support::{
    CONTENTS, Content, Temp, check_all, cjpeg, difference, from_pnm, has, picture, psnr, run,
    strict,
};

const SAMPLINGS: [(ChromaSampling, &str); 3] = [
    (ChromaSampling::Yuv420, "2x2"),
    (ChromaSampling::Yuv422, "2x1"),
    (ChromaSampling::Yuv444, "1x1"),
];

#[derive(Debug, Clone, Copy)]
struct Case {
    size: (u32, u32),
    channels: u8,
    content: Content,
    quality: u8,
    /// Index in [`SAMPLINGS`].
    sampling: usize,
    progressive: bool,
    optimize: bool,
}

/// The three ways to write a file, as (progressive, optimize).
const MODES: [(bool, bool); 3] = [(false, false), (false, true), (true, true)];

impl Case {
    fn source(&self) -> Samples {
        picture(self.size.0, self.size.1, self.channels, self.content)
    }

    fn options(&self) -> EncodeOptions {
        let mut options = EncodeOptions::default();
        options.quality = self.quality;
        options.sampling = SAMPLINGS[self.sampling].0;
        options.progressive = self.progressive;
        options.optimize = self.optimize;
        options
    }

    /// The file, which must not depend on the number of threads.
    fn encode(&self) -> Result<Vec<u8>, String> {
        let source = self.source();
        let mut options = self.options();
        options.max_threads = 1;
        let file = encode_samples(&source, &options).map_err(|error| format!("error: {error}"))?;
        for threads in [2, 16, 0] {
            options.max_threads = threads;
            if encode_samples(&source, &options).as_ref() != Ok(&file) {
                return Err(format!("not the same with {threads} threads"));
            }
        }
        Ok(file)
    }
}

fn check(case: &Case) -> Result<(), String> {
    in_djpeg(case).map_err(|problem| format!("{case:?}: {problem}"))
}

fn in_djpeg(case: &Case) -> Result<(), String> {
    let file = case.encode()?;
    let theirs = run("djpeg", &["-strict"], &file).map_err(|error| format!("djpeg: {error}"))?;
    let ours = decode_samples(&file).map_err(|error| format!("our decoder: {error}"))?;
    difference(&ours, &from_pnm(&theirs)).map_or(Ok(()), Err)
}

/// Every mode and sampling for these sizes, with the qualities in turn.
fn cases(sizes: impl IntoIterator<Item = (u32, u32)>, qualities: &[u8]) -> Vec<Case> {
    let mut cases = Vec::new();
    for (index, size) in sizes.into_iter().enumerate() {
        for (progressive, optimize) in MODES {
            for (sampling, channels) in [(0, 3), (1, 3), (2, 3), (0, 1)] {
                let turn = index + cases.len() / 12;
                cases.push(Case {
                    size,
                    channels,
                    content: CONTENTS[turn % 4],
                    quality: qualities[turn % qualities.len()],
                    sampling,
                    progressive,
                    optimize,
                });
            }
        }
    }
    cases
}

#[test]
fn every_quality() {
    if !has("djpeg") {
        return;
    }
    let mut cases = Vec::new();
    for quality in 1..=100 {
        for (progressive, optimize) in MODES {
            for (sampling, channels) in [(0, 3), (1, 3), (2, 3), (0, 1)] {
                cases.push(Case {
                    size: (45, 38),
                    channels,
                    content: CONTENTS[usize::from(quality) % 3],
                    quality,
                    sampling,
                    progressive,
                    optimize,
                });
            }
        }
    }
    check_all(&cases, check);
}

#[test]
fn small_and_larger_sizes() {
    if !has("djpeg") {
        return;
    }
    let small = (0..81).map(|index| {
        let side = |index: usize| [1, 2, 3, 7, 8, 9, 16, 17, 33][index];
        (side(index % 9), side(index / 9))
    });
    let sizes = small.chain([(301, 203), (640, 17), (13, 700)]);
    check_all(&cases(sizes, &[75, 100, 50, 92, 20]), check);
}

/// Every size up to 40x40, then thousands of pixels.
#[test]
#[ignore = "about a minute: see the top of the file"]
fn every_size() {
    if !has("djpeg") {
        return;
    }
    let small = (0..1600).map(|index| (index % 40 + 1, index / 40 + 1));
    let sizes = small.chain([(640, 480), (1027, 771), (2048, 1365), (3001, 2003)]);
    check_all(&cases(sizes, &[75, 100, 50, 92, 20]), check);
}

/// The planes of a file from the coefficients that the strict reader finds.
fn planes(file: &strict::File) -> Vec<Vec<f64>> {
    let clamp = |value: f64| value.clamp(0.0, 255.0);
    (file.components.iter())
        .map(|component| {
            let samples = strict::samples(component);
            samples.into_iter().map(clamp).collect()
        })
        .collect()
}

/// The most that a decoder may be from the exact inverse transform: libjpeg and ffmpeg have integer
/// ones, and round.
const ROUNDING: f64 = 1.5;

/// ffmpeg gives the planes as they are stored. Its transform may round otherwise than the exact
/// one, by 1 or 2. Only its errors count: it warns of a missing EOI for the files of `cjpeg` too.
#[test]
fn in_ffmpeg() {
    if !has("ffmpeg") {
        return;
    }
    let sizes = [(1, 1), (17, 9), (40, 33), (65, 70)];
    let cases = cases(sizes, &[30, 75, 90, 95]);
    check_all(&cases, |case| {
        let file = case.encode()?;
        let read = strict::read(&file).map_err(|error| format!("{case:?}: {error}"))?;
        let args = [
            "-v", "error", "-xerror", "-f", "mjpeg", "-i", "-", "-f", "rawvideo", "-",
        ];
        let theirs =
            run("ffmpeg", &args, &file).map_err(|error| format!("{case:?}: ffmpeg: {error}"))?;
        let exact = planes(&read).concat();
        if theirs.len() != exact.len() {
            let sizes = (theirs.len(), exact.len());
            return Err(format!("{case:?}: {sizes:?} samples in ffmpeg and here"));
        }
        let most = (theirs.iter().zip(&exact))
            .map(|(&theirs, exact)| (f64::from(theirs) - exact).abs())
            .fold(0.0, f64::max);
        if most > 2.5 {
            return Err(format!("{case:?}: {most} from the exact planes"));
        }
        Ok(())
    });
}

/// Twice the samples, each with 3/4 of the nearest one and 1/4 of the next. libjpeg repeats
/// the samples of a component of 1 or 2 columns instead, in both directions.
fn doubled(line: &[f64], length: usize, columns: usize) -> Vec<f64> {
    if columns <= 2 {
        return (0..length).map(|at| line[at / 2]).collect();
    }
    (0..length)
        .map(|at| {
            let near = at / 2;
            let next = if at % 2 == 0 {
                near.saturating_sub(1)
            } else {
                (near + 1).min(line.len() - 1)
            };
            line[near] * 0.75 + line[next] * 0.25
        })
        .collect()
}

/// Our decoder against the strict reader, which computes everything in floating point. This needs
/// no program.
#[test]
fn in_the_reader_of_the_standard() {
    let sizes = [(1, 1), (2, 3), (8, 8), (17, 9), (33, 40), (71, 66)];
    let cases = cases(sizes, &[10, 60, 85, 97]);
    check_all(&cases, |case| {
        let file = case.encode()?;
        let read = strict::read(&file).map_err(|error| format!("{case:?}: {error}"))?;
        let ours = decode_samples(&file).map_err(|error| format!("{case:?}: {error}"))?;
        let (width, height) = (read.width, read.height);
        let mut full = Vec::new();
        for (component, plane) in read.components.iter().zip(planes(&read)) {
            let mut rows: Vec<Vec<f64>> = (plane.chunks(component.width))
                .map(<[f64]>::to_vec)
                .collect();
            if component.width != width {
                rows = rows
                    .iter()
                    .map(|row| doubled(row, width, component.width))
                    .collect();
            }
            if component.height != height {
                let columns: Vec<Vec<f64>> = (0..width)
                    .map(|x| rows.iter().map(|row| row[x]).collect::<Vec<_>>())
                    .map(|column| doubled(&column, height, component.width))
                    .collect();
                rows = (0..height)
                    .map(|y| columns.iter().map(|column| column[y]).collect())
                    .collect();
            }
            full.push(rows.concat());
        }
        let mut most = 0.0f64;
        for (at, pixel) in ours.data.chunks(ours.channels.into()).enumerate() {
            let exact = if let [gray] = &full[..] {
                vec![gray[at]]
            } else {
                // T.871 clause 7.
                let [y, cb, cr] = [0, 1, 2].map(|index: usize| full[index][at]);
                let (cb, cr) = (cb - 128.0, cr - 128.0);
                vec![
                    y + 1.402 * cr,
                    y - 0.344_136 * cb - 0.714_136 * cr,
                    y + 1.772 * cb,
                ]
            };
            for (&ours, exact) in pixel.iter().zip(exact) {
                most = most.max((f64::from(ours) - exact.clamp(0.0, 255.0)).abs());
            }
        }
        // The errors of luma and chroma add up: 1.772 for blue, and the interpolation rounds.
        let limit = if ours.channels == 1 {
            ROUNDING
        } else {
            ROUNDING * 2.772 + 1.0
        };
        if most > limit {
            return Err(format!("{case:?}: {most} from the exact colours"));
        }
        Ok(())
    });
}

/// The coefficients that libjpeg reads are those of the strict reader: `jpegtran` writes them as a
/// file of the other kind, sequential or progressive.
#[test]
fn coefficients_in_jpegtran() {
    if !has("jpegtran") {
        return;
    }
    let sizes = [(1, 1), (17, 9), (40, 33), (65, 70)];
    check_all(&cases(sizes, &[30, 75, 90, 100]), |case| {
        let file = case.encode()?;
        let other: &[&str] = if case.progressive {
            &["-strict"]
        } else {
            &["-strict", "-progressive"]
        };
        let copy = run("jpegtran", other, &file).map_err(|error| format!("{case:?}: {error}"))?;
        let read = |file: &[u8]| {
            let file = strict::read(file).map_err(|error| format!("{case:?}: {error}"))?;
            let blocks = file.components.into_iter().map(|component| {
                let inside = component.width.div_ceil(8);
                // What completes the MCUs is not in every scan.
                let rows = component.blocks.chunks(component.across);
                (rows.take(component.height.div_ceil(8)))
                    .flat_map(|row| row[..inside].to_vec())
                    .collect::<Vec<_>>()
            });
            Ok::<_, String>(blocks.collect::<Vec<_>>())
        };
        if read(&file)? != read(&copy)? {
            return Err(format!("{case:?}: other coefficients"));
        }
        Ok(())
    });
}

/// The README promises the coefficients of `cjpeg -baseline`, with the same steps: those of every
/// block, and so the same pixels in any decoder.
#[test]
fn coefficients_of_cjpeg() {
    if !has("cjpeg") {
        return;
    }
    let mut cases = cases(
        [(1, 1), (2, 3), (17, 9), (40, 33), (131, 70)],
        &[1, 30, 75, 90, 100],
    );
    for quality in 1..=100 {
        for (sampling, channels) in [(0, 3), (1, 3), (2, 3), (0, 1)] {
            cases.push(Case {
                size: (45, 38),
                channels,
                content: CONTENTS[usize::from(quality) % 3],
                quality,
                sampling,
                progressive: false,
                optimize: true,
            });
        }
    }
    check_all(&cases, |case| {
        let quality = case.quality.to_string();
        let factors = SAMPLINGS[case.sampling].1;
        let mut args = vec!["-baseline", "-quality", &quality];
        if case.channels == 3 {
            args.extend(["-sample", factors]);
        }
        let theirs = strict::read(&cjpeg(&args, &case.source())?)?;
        let ours = strict::read(&case.encode()?).map_err(|error| format!("{case:?}: {error}"))?;
        for (index, (a, b)) in ours.components.iter().zip(&theirs.components).enumerate() {
            if a.quantization != b.quantization {
                return Err(format!("{case:?}: other steps in component {index}"));
            }
            // The blocks that only complete the MCUs are nowhere in a scan of one component.
            let (across, down) = (a.width.div_ceil(8), a.height.div_ceil(8));
            for (at, (a, b)) in a.blocks.iter().zip(&b.blocks).enumerate() {
                let (x, y) = (
                    at % theirs.components[index].across,
                    at / theirs.components[index].across,
                );
                if a != b && x < across && y < down {
                    return Err(format!("{case:?}: component {index}, block ({x}, {y})"));
                }
            }
        }
        Ok(())
    });
}

/// Tables made for the picture never give a larger file than those of the standard, but for the
/// tables themselves, which are never much larger.
#[test]
fn optimized_files_are_smaller() {
    for content in CONTENTS {
        for sampling in 0..3 {
            let mut case = Case {
                size: (200, 150),
                channels: 3,
                content,
                quality: 80,
                sampling,
                progressive: false,
                optimize: false,
            };
            let plain = case.encode().unwrap().len();
            case.optimize = true;
            let optimized = case.encode().unwrap().len();
            assert!(optimized < plain, "{case:?}: {optimized} and {plain} bytes");
        }
    }
}

/// Bytes and PSNR of RGB beside those of `cjpeg` with the same settings. `djpeg` decodes both.
#[test]
#[ignore = "prints a table: see the top of the file"]
fn table() {
    if !has("cjpeg") || !has("djpeg") {
        return;
    }
    let mut pictures = vec![
        ("photo".to_owned(), picture(1024, 768, 3, Content::Photo)),
        ("noise".to_owned(), picture(256, 256, 3, Content::Noise)),
    ];
    if let Some(directory) = std::env::var_os("HEIFER_JPEG_PHOTOS") {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "ppm") {
                let name = path.file_stem().unwrap().to_string_lossy().into_owned();
                pictures.push((name, from_pnm(&std::fs::read(&path).unwrap())));
            }
        }
    }
    println!(
        "{:12} {:8} {:11} {:>3} {:>9} {:>9} {:>7} {:>7} {:>7} {:>7}  same",
        "picture", "sampling", "mode", "q", "bytes", "cjpeg", "ratio", "PSNR", "cjpeg", "diff"
    );
    for (name, source) in &pictures {
        for (sampling, factors) in SAMPLINGS {
            for (progressive, optimize) in MODES {
                let mode = ["-baseline", "-optimize", "-progressive"]
                    [usize::from(optimize) + usize::from(progressive)];
                for quality in [10, 30, 50, 75, 85, 95, 100] {
                    let mut options = EncodeOptions::default();
                    options.quality = quality;
                    options.sampling = sampling;
                    options.progressive = progressive;
                    options.optimize = optimize;
                    let ours = match encode_samples(source, &options) {
                        Ok(ours) => ours,
                        Err(error) => {
                            println!("{name:12} {factors:8} {mode:11} {quality:3} {error}");
                            continue;
                        }
                    };
                    let quality = quality.to_string();
                    let mut args = vec!["-quality", &quality, "-sample", factors, mode];
                    // Without it, steps over 255 below quality 25: not for this comparison.
                    if mode != "-baseline" {
                        args.push("-baseline");
                    }
                    let theirs = cjpeg(&args, source).unwrap();
                    let [a, b] = [&ours, &theirs].map(|file| {
                        let file = Temp::new(file);
                        from_pnm(&run("djpeg", &[file.path()], &[]).unwrap())
                    });
                    let same = if a == b { "pixels" } else { "no" };
                    let same = if ours == theirs { "file" } else { same };
                    let (a, b) = (psnr(source, &a), psnr(source, &b));
                    println!(
                        "{name:12} {factors:8} {mode:11} {quality:>3} {:9} {:9} {:7.4} {a:7.3} {b:7.3} {:+7.3}  {same}",
                        ours.len(),
                        theirs.len(),
                        ours.len() as f64 / theirs.len() as f64,
                        a - b,
                    );
                }
            }
        }
    }
}
