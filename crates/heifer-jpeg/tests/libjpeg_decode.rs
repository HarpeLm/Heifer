//! The decoder against libjpeg-turbo: `djpeg` with its default settings must give the same samples
//! for files of `cjpeg` and for files made by hand. Skipped when the programs are missing.
//!
//! A part of the combinations runs each time. For all of them, about a minute with 4 cores:
//! `cargo test --release -p heifer-jpeg --test libjpeg_decode -- --ignored`

mod libjpeg_support;

use heifer_jpeg::{
    ColorType, Options, Samples, decode_rgba8, decode_samples, decode_samples_with_options,
    read_info,
};
use libjpeg_support::builder::{Picture, adobe, jfif};
use libjpeg_support::{
    CONTENTS, Content, Temp, check_all, cjpeg, difference, from_pnm, has, picture, run,
};

/// Sampling factors for `cjpeg -sample`: the usual ones, then odd ones. At most 10 blocks per MCU,
/// and the factors of each component divide the largest ones: libjpeg does no other.
const SAMPLINGS: [&str; 26] = [
    "1x1",
    "2x1",
    "2x2",
    "1x2",
    "4x1",
    "4x2",
    "1x4",
    "2x4",
    "3x1",
    "1x3",
    "3x2",
    "2x3",
    "2x2,2x1,2x1",
    "2x2,1x2,1x2",
    "2x2,2x1,1x2",
    "2x2,1x1,2x2",
    "2x1,1x2,1x1",
    "1x1,2x2,1x1",
    "1x1,1x1,2x2",
    "1x2,2x1,2x2",
    "1x1,2x1,1x2",
    "4x1,2x1,1x1",
    "4x2,1x1,1x1",
    "1x4,1x2,1x1",
    "4x1,1x1,4x1",
    "2x2,2x2,1x1",
];

/// Every combination of a side of 1 to 40 is too long for each run: these are around the limits of
/// blocks and MCUs.
const SIZES: [(u32, u32); 14] = [
    (1, 1),
    (2, 1),
    (1, 3),
    (3, 2),
    (5, 9),
    (7, 16),
    (8, 8),
    (9, 7),
    (15, 17),
    (16, 33),
    (17, 1),
    (25, 24),
    (33, 31),
    (40, 39),
];

struct Case {
    size: (u32, u32),
    channels: u8,
    content: Content,
    args: Vec<String>,
}

fn case(size: (u32, u32), channels: u8, content: Content, args: &str) -> Case {
    Case {
        size,
        channels,
        content,
        args: args.split(' ').map(str::to_owned).collect(),
    }
}

/// Decodes with 1, 2 and many threads, and as RGBA: always the same samples.
fn decode(file: &[u8]) -> Result<Samples, String> {
    let with = |max_threads| {
        let mut options = Options::new();
        options.max_threads = max_threads;
        decode_samples_with_options(file, &options)
    };
    let samples = with(1);
    for threads in [2, 16, 0] {
        if with(threads) != samples {
            return Err(format!("not the same with {threads} threads"));
        }
    }
    let samples = samples.map_err(|error| format!("error: {error}"))?;
    let info = read_info(file).map_err(|error| format!("read_info: {error}"))?;
    if (info.width, info.height) != (samples.width, samples.height) {
        return Err("the size of read_info differs".into());
    }
    let image = decode_rgba8(file).map_err(|error| format!("decode_rgba8: {error}"))?;
    let expected: Vec<_> = (samples.data.chunks(samples.channels.into()))
        .flat_map(|pixel| match *pixel {
            [gray] => [gray, gray, gray, 255],
            [r, g, b] => [r, g, b, 255],
            [c, m, y, k] => {
                let [r, g, b] = [c, m, y].map(|ink| product(255 - ink, 255 - k));
                [r, g, b, 255]
            }
            _ => unreachable!("1, 3 or 4 channels"),
        })
        .collect();
    if image.data != expected {
        return Err("RGBA and samples differ".into());
    }
    Ok(samples)
}

/// `a * b / 255`, rounded.
fn product(a: u8, b: u8) -> u8 {
    ((u32::from(a) * u32::from(b) + 127) / 255) as u8
}

fn against_djpeg(file: &[u8]) -> Result<(), String> {
    let expected = from_pnm(&run("djpeg", &[], file).map_err(|error| format!("djpeg: {error}"))?);
    difference(&decode(file)?, &expected).map_or(Ok(()), Err)
}

fn check(case: &Case) -> Result<(), String> {
    let (width, height) = case.size;
    let source = picture(width, height, case.channels, case.content);
    let args: Vec<_> = case.args.iter().map(String::as_str).collect();
    let name = format!("{width}x{height} {:?} {}", case.content, args.join(" "));
    cjpeg(&args, &source)
        .and_then(|file| against_djpeg(&file))
        .map_err(|problem| format!("{name}: {problem}"))
}

fn missing() -> bool {
    !has("cjpeg") || !has("djpeg")
}

#[test]
fn samplings_and_modes() {
    if missing() {
        return;
    }
    let mut cases = Vec::new();
    for sampling in SAMPLINGS {
        for (index, size) in SIZES.into_iter().enumerate() {
            for (number, mode) in ["-optimize", "-progressive", "-restart 1B"]
                .iter()
                .enumerate()
            {
                let content = CONTENTS[(index + number) % 4];
                let quality = [90, 60, 100][index % 3];
                let args = format!("-quality {quality} -sample {sampling} {mode}");
                cases.push(case(size, 3, content, &args));
            }
        }
    }
    check_all(&cases, check);
}

#[test]
fn gray_and_rgb() {
    if missing() {
        return;
    }
    let mut cases = Vec::new();
    for size in SIZES {
        for mode in ["-optimize", "-progressive", "-restart 2B", "-restart 1"] {
            cases.push(case(
                size,
                1,
                Content::Photo,
                &format!("-quality 85 {mode}"),
            ));
            // One component with factors: its blocks are still in simple rows (A.2.2).
            for sampling in ["2x2", "1x2", "4x1", "3x3", "4x4"] {
                let args = format!("-quality 85 -grayscale -sample {sampling} {mode}");
                cases.push(case(size, 3, Content::Noise, &args));
            }
            for sampling in ["1x1", "2x2", "2x1,1x1,2x1", "1x1,2x2,1x1"] {
                let args = format!("-quality 95 -rgb -sample {sampling} {mode}");
                cases.push(case(size, 3, Content::Photo, &args));
            }
        }
    }
    check_all(&cases, check);
}

/// Below quality 25, the steps need 16 bits.
#[test]
fn qualities() {
    if missing() {
        return;
    }
    let mut cases = Vec::new();
    for quality in 1..=100 {
        let content = CONTENTS[quality % 3];
        for (sampling, mode) in [("1x1", "-progressive"), ("2x2", "-optimize")] {
            let args = format!("-quality {quality} -sample {sampling} {mode}");
            cases.push(case((37, 29), 3, content, &args));
        }
        let args = format!("-quality {quality},{} -baseline -sample 2x1", 101 - quality);
        cases.push(case((37, 29), 3, content, &args));
    }
    check_all(&cases, check);
}

/// Steps of up to 65535 for every coefficient.
#[test]
fn wide_quantization_tables() {
    if missing() {
        return;
    }
    let table = |step: &dyn Fn(u32) -> u32| -> String {
        (0..64).map(|k| format!("{} ", step(k))).collect()
    };
    let tables = [
        table(&|k| 1 + k * 20),
        table(&|k| 300 + k),
        table(&|k| if k == 0 { 1 } else { 32767 }),
        table(&|k| if k < 10 { 7 } else { 65535 }),
    ]
    .map(|table| Temp::new(format!("{table}\n{table}").as_bytes()));
    let mut cases = Vec::new();
    for file in &tables {
        for content in CONTENTS {
            for mode in ["-optimize", "-progressive"] {
                let args = format!("-qtables {} -quality 50 {mode}", file.path());
                cases.push(case((41, 27), 3, content, &args));
            }
        }
    }
    check_all(&cases, check);
}

/// Scripts for `cjpeg -scans` with every bit of every coefficient.
const COMPLETE_SCRIPTS: [&str; 8] = [
    "0; 1; 2;",
    "0; 1 2;",
    "0 2; 1;",
    "2; 0 1;",
    // Progressive.
    "0 1 2: 0-0, 0, 0; 0: 1-63, 0, 0; 1: 1-63, 0, 0; 2: 1-63, 0, 0;",
    "0: 0-0, 0, 3; 1 2: 0-0, 0, 0; 2: 1-63, 0, 2; 0: 0-0, 3, 2; 0: 0-0, 2, 1; 0: 0-0, 1, 0; \
     2: 1-63, 2, 1; 2: 1-63, 1, 0; 0: 20-63, 0, 0; 0: 1-19, 0, 1; 0: 1-19, 1, 0; 1: 1-63, 0, 0;",
    "0 1 2: 0-0, 0, 1; 0: 1-1, 0, 4; 0: 1-1, 4, 3; 0: 1-1, 3, 2; 0: 1-1, 2, 1; 0: 1-1, 1, 0; \
     0: 2-63, 0, 2; 0: 2-63, 2, 1; 0: 2-63, 1, 0; 1: 1-63, 0, 1; 2: 1-63, 0, 1; 1: 1-63, 1, 0; \
     2: 1-63, 1, 0; 0 1 2: 0-0, 1, 0;",
    // Bands out of order.
    "0 1 2: 0-0, 0, 0; 0: 6-63, 0, 0; 0: 3-5, 0, 0; 0: 1-2, 0, 0; 2: 1-63, 0, 0; 1: 1-63, 0, 0;",
];

#[test]
fn scan_scripts() {
    if missing() {
        return;
    }
    let scripts = COMPLETE_SCRIPTS.map(|script| Temp::new(script.as_bytes()));
    let mut cases = Vec::new();
    for script in &scripts {
        for sampling in ["1x1", "2x2", "2x1", "4x2", "2x2,2x1,1x2", "1x1,2x2,1x1"] {
            for size in [(1, 1), (9, 17), (39, 25), (64, 48)] {
                for restart in ["", " -restart 3B", " -restart 1"] {
                    let args = format!("-scans {} -sample {sampling}{restart}", script.path());
                    cases.push(case(size, 3, Content::Photo, &args));
                    cases.push(case(size, 3, Content::Noise, &args));
                }
            }
        }
    }
    // Alone in their scans, components can have more than 10 blocks in an MCU.
    for sampling in ["3x3", "4x4", "4x4,2x2,1x1"] {
        for size in [(1, 1), (33, 47), (70, 50)] {
            let args = format!("-scans {} -sample {sampling}", scripts[0].path());
            cases.push(case(size, 3, Content::Photo, &args));
        }
    }
    check_all(&cases, check);
}

/// Progressive files that end before all the bits. `djpeg` guesses the coefficients that it lacks
/// from the neighbouring blocks ("block smoothing"), and has no option against it. `jpegtran` makes
/// a sequential file of what is there, which `djpeg` shows as it is: that is what must come out.
#[test]
fn unfinished_progressive_files() {
    if missing() || !has("jpegtran") {
        return;
    }
    let scripts = [
        "0 1 2: 0-0, 0, 0;",
        "0 1 2: 0-0, 0, 3;",
        "0 1 2: 0-0, 0, 1; 0: 1-5, 0, 2;",
        "0 1 2: 0-0, 0, 1; 0: 1-5, 0, 2; 2: 1-63, 0, 1; 1: 1-63, 0, 1; 0: 6-63, 0, 2; 0: 1-63, 2, 1;",
    ]
    .map(|script| Temp::new(script.as_bytes()));
    let mut cases = Vec::new();
    for script in &scripts {
        for sampling in ["1x1", "2x2"] {
            let args = format!("-scans {} -sample {sampling}", script.path());
            cases.push(case((64, 48), 3, Content::Photo, &args));
            cases.push(case((39, 25), 3, Content::Noise, &args));
        }
    }
    check_all(&cases, |case| {
        let (width, height) = case.size;
        let source = picture(width, height, 3, case.content);
        let args: Vec<_> = case.args.iter().map(String::as_str).collect();
        let file = cjpeg(&args, &source)?;
        let sequential = run("jpegtran", &[], &file)?;
        let expected = from_pnm(&run("djpeg", &[], &sequential)?);
        let problem = difference(&decode(&file)?, &expected);
        problem.map_or(Ok(()), |problem| {
            Err(format!("{width}x{height} {}: {problem}", args.join(" ")))
        })
    });
}

/// Deterministic numbers.
struct Random(u32);

impl Random {
    fn below(&mut self, limit: u32) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (self.0 >> 12) % limit
    }
}

/// A block with a few coefficients anywhere. Past the range of 8 bits, but not far enough to
/// overflow the 16 bits of a transform.
fn block(random: &mut Random) -> [i32; 64] {
    let mut block = [0; 64];
    block[0] = random.below(1600) as i32 - 800;
    for _ in 0..random.below(8) {
        block[1 + random.below(63) as usize] = random.below(600) as i32 - 300;
    }
    block
}

/// What identifiers and markers say about the colours.
#[test]
fn colour_spaces() {
    if missing() {
        return;
    }
    let heads = [
        ("nothing", Vec::new(), None),
        ("JFIF", jfif(), None),
        ("Adobe 0", adobe(0), Some(0)),
        ("Adobe 1", adobe(1), Some(1)),
        ("JFIF and Adobe 0", [jfif(), adobe(0)].concat(), None),
    ];
    let mut problems = Vec::new();
    for ids in [*b"\x01\x02\x03", *b"RGB", *b"\0\x01\x02", *b"YCc", *b"rgb"] {
        for (name, head, transform) in &heads {
            let mut random = Random(7);
            let factors = ids.map(|id| (id, 1, 1));
            let mut picture = Picture::new((20, 12), &factors, |_, _, _| block(&mut random));
            picture.head = head.clone();
            let file = picture.file(&[&[0, 1, 2]]);
            let rgb = match transform {
                Some(0) => true,
                None => ids == *b"RGB" && head.is_empty(),
                _ => false,
            };
            let expected = if rgb {
                ColorType::Rgb
            } else {
                ColorType::YCbCr
            };
            if read_info(&file).map(|info| info.color_type) != Ok(expected) {
                problems.push(format!("{ids:?}, {name}: read_info"));
            }
            let expected = from_pnm(&run("djpeg", &[], &file).unwrap());
            match decode(&file).map(|ours| difference(&ours, &expected)) {
                Ok(None) => {}
                other => problems.push(format!("{ids:?}, {name}: {other:?}")),
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Coefficients that no encoder makes, in every sampling.
#[test]
fn random_coefficients() {
    if missing() {
        return;
    }
    let factors: [[(u8, u8, u8); 3]; 6] = [
        [(1, 1, 1), (2, 1, 1), (3, 1, 1)],
        [(1, 2, 2), (2, 1, 1), (3, 1, 1)],
        [(1, 2, 1), (2, 1, 1), (3, 1, 1)],
        [(1, 1, 2), (2, 1, 1), (3, 1, 1)],
        [(1, 4, 1), (2, 1, 1), (3, 2, 1)],
        [(1, 1, 1), (2, 2, 2), (3, 1, 2)],
    ];
    let cases: Vec<_> = (0..200).collect();
    check_all(&cases, |&seed| {
        let mut random = Random(seed);
        let size = (1 + random.below(50) as u16, 1 + random.below(50) as u16);
        let factors = &factors[seed as usize % factors.len()];
        let mut picture = Picture::new(size, factors, |_, _, _| block(&mut random));
        picture.head = jfif();
        picture.restart = [0, 0, 1, 5][seed as usize / 6 % 4];
        let scans: [&[&[usize]]; 3] = [&[&[0, 1, 2]], &[&[0], &[1], &[2]], &[&[1, 2], &[0]]];
        let file = picture.file(scans[seed as usize % 3]);
        against_djpeg(&file).map_err(|problem| format!("seed {seed}, {size:?}: {problem}"))
    });
}

/// `djpeg` gives CMYK files as RGB: each of these is the product of an ink and black, both as Adobe
/// stores them, 255 for no ink, whether the file has the marker of Adobe or not.
#[test]
fn cmyk() {
    if missing() {
        return;
    }
    let mut problems = Vec::new();
    for (name, head, color_type) in [
        ("no marker", Vec::new(), ColorType::Cmyk),
        ("Adobe 0", adobe(0), ColorType::Cmyk),
        ("Adobe 2", adobe(2), ColorType::Ycck),
    ] {
        for (h, v) in [(1, 1), (2, 1), (2, 2), (1, 2)] {
            for white in [false, true] {
                let mut random = Random(u32::from(h + 2 * v));
                let factors = [(1, h, v), (2, 1, 1), (3, 1, 1), (4, h, v)];
                let mut picture = Picture::new((37, 21), &factors, |component, _, _| {
                    if component == 3 && white {
                        // 255 everywhere, to see the other channels as they are.
                        let mut block = [0; 64];
                        block[0] = 1016;
                        return block;
                    }
                    block(&mut random)
                });
                picture.head = head.clone();
                let file = picture.file(&[&[0, 1, 2, 3]]);
                let name = format!("{name}, {h}x{v}, white {white}");
                let info = read_info(&file).map(|info| info.color_type);
                if info != Ok(color_type) {
                    problems.push(format!("{name}: read_info gives {info:?}"));
                }
                let expected = from_pnm(&run("djpeg", &[], &file).unwrap());
                let ours = match decode(&file) {
                    Ok(ours) => ours,
                    Err(problem) => {
                        problems.push(format!("{name}: {problem}"));
                        continue;
                    }
                };
                let stored = |value: u8| if head.is_empty() { value } else { 255 - value };
                let data = (ours.data.chunks(4))
                    .flat_map(|p| [p[0], p[1], p[2]].map(|ink| product(stored(ink), stored(p[3]))))
                    .collect();
                let rgb = Samples::new(ours.width, ours.height, 3, data);
                if let Some(problem) = difference(&rgb, &expected) {
                    problems.push(format!("{name}: {problem}"));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The other files of `data`, which are also the first ones of the fuzzer.
#[test]
fn data_files() {
    if !has("djpeg") {
        return;
    }
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.ends_with(".jpg") && !name.starts_with("cmyk") {
            files.push((name, std::fs::read(path).unwrap()));
        }
    }
    check_all(&files, |(name, file)| {
        against_djpeg(file).map_err(|problem| format!("{name}: {problem}"))
    });
}

/// Files of Pillow, with what it decodes: see `data/README.md`. They need no program.
#[test]
fn cmyk_of_pillow() {
    let files: [(&str, &[u8], &[u8]); 2] = [
        (
            "4:4:4",
            include_bytes!("data/cmyk_444.jpg"),
            include_bytes!("data/cmyk_444.raw"),
        ),
        (
            "4:2:0, progressive",
            include_bytes!("data/cmyk_420_progressive.jpg"),
            include_bytes!("data/cmyk_420_progressive.raw"),
        ),
    ];
    for (name, file, expected) in files {
        let expected = Samples::new(29, 19, 4, expected.to_vec());
        let ours = decode_samples(file).expect(name);
        assert_eq!(difference(&ours, &expected), None, "{name}");
    }
}

/// Pictures large enough for several threads.
#[test]
fn larger() {
    if missing() {
        return;
    }
    let mut cases = Vec::new();
    for sampling in ["1x1", "2x1", "2x2", "1x2", "4x1"] {
        for mode in ["-optimize", "-progressive", "-restart 1", "-restart 7B"] {
            let args = format!("-quality 88 -sample {sampling} {mode}");
            cases.push(case((517, 389), 3, Content::Photo, &args));
        }
    }
    check_all(&cases, check);
}

/// Every size up to 40x40, with every sampling, in the four modes, then thousands of pixels.
#[test]
#[ignore = "about a minute: see the top of the file"]
fn every_size() {
    if missing() {
        return;
    }
    let modes = ["-optimize", "-progressive", "-restart 1B", "-restart 1"];
    let mut cases = Vec::new();
    for (number, sampling) in SAMPLINGS.into_iter().enumerate() {
        for index in 0..1600 {
            let size = (index % 40 + 1, index / 40 + 1);
            let turn = index as usize + size.1 as usize + number;
            let content = CONTENTS[turn / 4 % 3];
            let args = format!("-quality 92 -sample {sampling} {}", modes[turn % 4]);
            cases.push(case(size, 3, content, &args));
        }
    }
    for index in 0..1600 {
        let size = (index % 40 + 1, index / 40 + 1);
        let mode = modes[(index % 4) as usize];
        cases.push(case(
            size,
            1,
            Content::Photo,
            &format!("-quality 80 {mode}"),
        ));
        let args = format!("-quality 97 -rgb {mode}");
        cases.push(case(size, 3, Content::Noise, &args));
    }
    for size in [(640, 480), (1027, 771), (2048, 1365), (3001, 2003)] {
        for sampling in ["1x1", "2x1", "2x2", "1x2", "4x1", "4x2", "2x2,2x1,1x2"] {
            for mode in modes {
                for (quality, content) in [(75, Content::Photo), (100, Content::Noise)] {
                    let args = format!("-quality {quality} -sample {sampling} {mode}");
                    cases.push(case(size, 3, content, &args));
                }
            }
        }
        cases.push(case(size, 1, Content::Photo, "-progressive"));
        cases.push(case(size, 1, Content::Noise, "-restart 1"));
    }
    check_all(&cases, check);
}
