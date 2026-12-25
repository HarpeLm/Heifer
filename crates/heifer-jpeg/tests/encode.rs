//! What the encoder writes: read back by the decoder and by `djpeg`, and the same as what `cjpeg`
//! writes. The tests that need these programs of libjpeg-turbo skip without them.

use std::io::Write;
use std::process::{Command, Stdio};

use heifer_jpeg::{
    ChromaSampling, ColorType, EncodeOptions, Error, Image, Samples, decode_rgba8, decode_samples,
    encode, encode_samples, read_info,
};

const SAMPLINGS: [ChromaSampling; 3] = [
    ChromaSampling::Yuv420,
    ChromaSampling::Yuv422,
    ChromaSampling::Yuv444,
];

const SIZES: [(u32, u32); 14] = [
    (1, 1),
    (1, 17),
    (17, 1),
    (2, 3),
    (7, 9),
    (8, 8),
    (9, 8),
    (15, 33),
    (16, 16),
    (31, 18),
    (33, 15),
    (24, 24),
    (97, 130),
    (250, 41),
];

/// Waves with discs and a little noise. `kind` 1 is noise only, and 2 is almost flat.
fn picture(width: u32, height: u32, channels: u8, kind: u32) -> Samples {
    let mut state = width << 16 | height << 2 | 1;
    let mut data = Vec::new();
    for y in 0..height {
        for x in 0..width {
            for channel in 0..u32::from(channels) {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let noise = state >> 24;
                let wave = (x * (3 + channel) / 2 + y * 2) % 511;
                let wave = wave.min(510 - wave);
                let disc = if (x / 17 + y / 23) % 5 == 0 { 90 } else { 0 };
                data.push(match kind {
                    0 => (wave + disc + noise / 16).min(255),
                    1 => noise,
                    _ => 120 + u32::from(noise > 254) * 8,
                } as u8);
            }
        }
    }
    Samples::new(width, height, channels, data)
}

fn options(quality: u8, sampling: ChromaSampling, mode: &str) -> EncodeOptions {
    let mut options = EncodeOptions::default();
    options.quality = quality;
    options.sampling = sampling;
    options.optimize = mode == "-optimize";
    options.progressive = mode == "-progressive";
    options
}

const MODES: [&str; 3] = ["-baseline", "-optimize", "-progressive"];

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    let square = |(&a, &b): (&u8, &u8)| (f64::from(a) - f64::from(b)).powi(2);
    let error = a.iter().zip(b).map(square).sum::<f64>() / a.len() as f64;
    10.0 * (65025.0 / error.max(1e-9)).log10()
}

/// Whether a program of libjpeg-turbo is there. Other ones may write other files.
fn found(program: &str) -> bool {
    let output = Command::new(program).arg("-version").output();
    let found = output.is_ok_and(|output| {
        let text = [output.stdout, output.stderr].concat();
        String::from_utf8_lossy(&text).contains("libjpeg-turbo")
    });
    if !found {
        eprintln!("skipped: no {program} of libjpeg-turbo");
    }
    found
}

fn run(program: &str, arguments: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let output = std::thread::scope(|scope| {
        scope.spawn(move || stdin.write_all(input).unwrap());
        child.wait_with_output().unwrap()
    });
    let messages = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success() && messages.is_empty(), "{messages}");
    output.stdout
}

fn pnm(samples: &Samples) -> Vec<u8> {
    let kind = if samples.channels == 1 { 5 } else { 6 };
    let mut out = format!("P{kind}\n{} {}\n255\n", samples.width, samples.height).into_bytes();
    out.extend(&samples.data);
    out
}

#[test]
fn round_trips() {
    for (width, height) in SIZES {
        for channels in [1, 3] {
            let source = picture(width, height, channels, 0);
            for sampling in SAMPLINGS {
                let mut pixels: Option<Samples> = None;
                for mode in MODES {
                    let file = encode_samples(&source, &options(90, sampling, mode)).unwrap();
                    let info = read_info(&file).unwrap();
                    assert_eq!((info.width, info.height), (width, height));
                    assert_eq!(info.progressive, mode == "-progressive");
                    let expected = match sampling {
                        _ if channels == 1 => (1, 1),
                        ChromaSampling::Yuv420 => (2, 2),
                        ChromaSampling::Yuv422 => (2, 1),
                        _ => (1, 1),
                    };
                    assert_eq!(info.sampling[0], expected);
                    // How the coefficients are written changes nothing.
                    let decoded = decode_samples(&file).unwrap();
                    if let Some(pixels) = &pixels {
                        assert_eq!(&decoded, pixels, "{width}x{height} {sampling:?} {mode}");
                    }
                    pixels = Some(decoded);
                }
                if channels == 1 || sampling == ChromaSampling::Yuv444 {
                    let psnr = psnr(&source.data, &pixels.unwrap().data);
                    assert!(psnr > 30.0, "{width}x{height}x{channels}: {psnr}");
                }
            }
        }
    }
}

#[test]
fn every_quality() {
    let source = picture(70, 50, 3, 0);
    let mut last = 0.0;
    for quality in 1..=100 {
        let mut pixels = Vec::new();
        for mode in MODES {
            let options = options(quality, ChromaSampling::Yuv444, mode);
            pixels.push(decode_samples(&encode_samples(&source, &options).unwrap()).unwrap());
        }
        assert!(pixels.iter().all(|other| other == &pixels[0]));
        let psnr = psnr(&source.data, &pixels[0].data);
        assert!(psnr > last - 1.0, "quality {quality}: {psnr} after {last}");
        last = psnr;
    }
    assert!(last > 45.0, "{last}");
}

#[test]
fn longest_sides() {
    for (width, height) in [(65535, 1), (1, 65535), (65535, 9), (9, 65535)] {
        let source = picture(width, height, 3, 0);
        for mode in MODES {
            for sampling in SAMPLINGS {
                let file = encode_samples(&source, &options(80, sampling, mode)).unwrap();
                let decoded = decode_samples(&file).unwrap();
                assert_eq!((decoded.width, decoded.height), (width, height));
                assert!(psnr(&source.data, &decoded.data) > 20.0);
            }
        }
    }
}

/// More flat blocks than what a symbol can say, with bits of older coefficients between them.
#[test]
fn long_runs_of_blocks() {
    let flat = Samples::new(2048, 1200, 1, vec![130; 2048 * 1200]);
    let sparse = picture(2048, 1200, 1, 2);
    for source in [flat, sparse] {
        for quality in [30, 75, 95] {
            let sampling = ChromaSampling::Yuv420;
            let [baseline, progressive] = [MODES[0], MODES[2]].map(|mode| {
                let file = encode_samples(&source, &options(quality, sampling, mode)).unwrap();
                if found("djpeg") {
                    let decoded = decode_samples(&file).unwrap();
                    assert!(run("djpeg", &["-pnm"], &file) == pnm(&decoded));
                }
                decode_samples(&file).unwrap()
            });
            assert!(baseline == progressive, "quality {quality}");
        }
    }
}

/// `cjpeg -baseline` has the same default behaviour, but for one limit of its memory in very long
/// runs: the files are the same ones.
#[test]
fn same_files_as_cjpeg() {
    if !found("cjpeg") {
        return;
    }
    for (width, height) in SIZES.into_iter().chain([(500, 380)]) {
        for (channels, kind) in [(1, 0), (3, 0), (3, 1)] {
            let source = picture(width, height, channels, kind);
            for quality in [1, 24, 50, 75, 93, 100] {
                for (sampling, name) in SAMPLINGS.into_iter().zip(["2x2", "2x1", "1x1"]) {
                    // Sampling means nothing in a gray file, but `cjpeg` writes it.
                    if channels == 1 && name != "1x1" {
                        continue;
                    }
                    for mode in MODES {
                        let file = encode_samples(&source, &options(quality, sampling, mode));
                        let quality = quality.to_string();
                        let arguments = ["-baseline", mode, "-quality", &quality, "-sample", name];
                        let expected = run("cjpeg", &arguments, &pnm(&source));
                        assert!(
                            file.unwrap() == expected,
                            "{width}x{height}x{channels} {arguments:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn djpeg_reads_the_same_pixels() {
    if !found("djpeg") {
        return;
    }
    for (width, height) in SIZES {
        for channels in [1, 3] {
            let source = picture(width, height, channels, 0);
            for sampling in SAMPLINGS {
                for mode in MODES {
                    let file = encode_samples(&source, &options(75, sampling, mode)).unwrap();
                    let expected = pnm(&decode_samples(&file).unwrap());
                    assert!(run("djpeg", &["-pnm"], &file) == expected);
                }
            }
        }
    }
}

#[test]
fn threads_change_nothing() {
    for (channels, kind) in [(1, 0), (3, 0), (3, 1), (3, 2)] {
        let source = picture(1000, 811, channels, kind);
        for sampling in SAMPLINGS {
            for mode in MODES {
                let mut options = options(85, sampling, mode);
                options.max_threads = 1;
                let expected = encode_samples(&source, &options).unwrap();
                for threads in [2, 3, 64, 0] {
                    options.max_threads = threads;
                    let file = encode_samples(&source, &options).unwrap();
                    assert!(file == expected, "{threads} threads {sampling:?} {mode}");
                }
            }
        }
    }
}

#[test]
fn optimized_files_are_smaller() {
    for kind in 0..3 {
        let source = picture(300, 200, 3, kind);
        let size = |mode| {
            let options = options(75, ChromaSampling::Yuv420, mode);
            encode_samples(&source, &options).unwrap().len()
        };
        assert!(size("-optimize") < size("-baseline"), "{kind}");
    }
}

#[test]
fn images_give_the_file_of_their_colours() {
    let rgb = picture(37, 21, 3, 0);
    let options = EncodeOptions::default();
    let expected = encode_samples(&rgb, &options).unwrap();
    // Alpha is dropped, and the colours under transparent pixels stay.
    let pixels = rgb.data.chunks(3).zip([255, 0, 9].into_iter().cycle());
    let rgba: Vec<u8> = pixels
        .flat_map(|(rgb, alpha)| [rgb[0], rgb[1], rgb[2], alpha])
        .collect();
    let wide = rgba.iter().map(|&value| u16::from(value)).collect();
    let image = Image::new(37, 21, 8, true, rgba);
    assert!(encode(&image, &options).unwrap() == expected);
    let wide = Image::<u16>::new(37, 21, 8, true, wide);
    assert!(encode(&wide, &options).unwrap() == expected);
    assert!(!decode_rgba8(&expected).unwrap().has_alpha);

    let gray = Image::new(5, 4, 8, false, vec![200u8; 80]);
    let info = read_info(&encode(&gray, &options).unwrap()).unwrap();
    assert_eq!(info.color_type, ColorType::YCbCr);
}

#[test]
fn wrong_input() {
    let options = EncodeOptions::default();
    let refused = |samples: Samples, options: &EncodeOptions| {
        assert!(matches!(
            encode_samples(&samples, options),
            Err(Error::InvalidInput(_))
        ));
    };
    for quality in [0, 101, 255] {
        let mut options = options.clone();
        options.quality = quality;
        refused(picture(4, 4, 3, 0), &options);
    }
    for (width, height) in [
        (0, 1),
        (1, 0),
        (0, 0),
        (65536, 1),
        (1, 65536),
        (u32::MAX, u32::MAX),
    ] {
        let count = (u64::from(width) * u64::from(height)).min(65536);
        refused(
            Samples::new(width, height, 1, vec![0; count as usize]),
            &options,
        );
    }
    for channels in [0, 2, 4, 5, 255] {
        refused(
            Samples::new(2, 2, channels, vec![0; 4 * usize::from(channels)]),
            &options,
        );
    }
    for length in [0, 11, 13, 16] {
        refused(Samples::new(2, 2, 3, vec![0; length]), &options);
    }

    // `Image::new` may check the number of samples, but the fields are public.
    let mut image = Image::new(2, 2, 8, false, vec![0u8; 16]);
    assert!(encode(&image, &options).is_ok());
    for length in [0, 12, 15, 17, 18, 20] {
        image.data.resize(length, 0);
        assert!(matches!(
            encode(&image, &options),
            Err(Error::InvalidInput(_))
        ));
    }
    let deep = Image::<u16>::new(2, 2, 10, false, vec![0; 16]);
    assert!(matches!(
        encode(&deep, &options),
        Err(Error::InvalidInput(_))
    ));
}
