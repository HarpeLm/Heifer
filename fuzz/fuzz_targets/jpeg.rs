//! JPEG decoding of arbitrary bytes: must never panic, every API must agree on the file, and the
//! result must not depend on the threads.
#![no_main]
use heifer_jpeg::{
    ColorType, EncodeOptions, Options, Samples, decode_samples_with_options, decode_with_options,
    encode_samples, read_info, read_metadata,
};
use libfuzzer_sys::fuzz_target;

/// Small budgets keep a small input from claiming gigabytes.
const OPTIONS: Options = Options {
    max_pixels: 1 << 16,
    max_alloc: 16 * 1024 * 1024,
    max_threads: 1,
};

/// A file that must decode within these budgets: otherwise the target would only test the limits.
const KNOWN: &[u8] = include_bytes!("../../crates/heifer-jpeg/tests/data/progressive_420.jpg");

/// The samples of an image as RGBA.
fn expand(samples: &Samples) -> Vec<u8> {
    let ink =
        |ink: u8, black: u8| ((u32::from(255 - ink) * u32::from(255 - black) + 127) / 255) as u8;
    samples
        .data
        .chunks_exact(samples.channels.into())
        .flat_map(|pixel| match *pixel {
            [gray] => [gray, gray, gray, 255],
            [r, g, b] => [r, g, b, 255],
            [c, m, y, k] => [ink(c, k), ink(m, k), ink(y, k), 255],
            _ => unreachable!("1, 3 or 4 channels"),
        })
        .collect()
}

fuzz_target!(init: decode_samples_with_options(KNOWN, &OPTIONS).map(drop).expect("a file"), |data: &[u8]| {
    let info = read_info(data);
    let samples = decode_samples_with_options(data, &OPTIONS);
    for max_threads in [2, 5] {
        let options = Options {
            max_threads,
            ..OPTIONS
        };
        let other = decode_samples_with_options(data, &options) == samples;
        assert!(other, "the result depends on the threads");
    }
    let image = decode_with_options::<u16>(data, &OPTIONS);
    let rgba = decode_with_options::<u8>(data, &OPTIONS);
    if let Ok(image) = &image {
        // They need less memory.
        let rgba = rgba.as_ref().expect("8-bit samples decode too");
        assert!(samples.is_ok(), "samples decode too");
        assert_eq!(image.bit_depth, 8);
        assert!(
            rgba.data
                .iter()
                .map(|&v| u16::from(v))
                .eq(image.data.iter().copied())
        );
    }
    if let Ok(samples) = &samples {
        let info = info
            .as_ref()
            .expect("a file that decodes has a description");
        assert_eq!((info.width, info.height), (samples.width, samples.height));
        let channels = match info.color_type {
            ColorType::Gray => 1,
            ColorType::YCbCr | ColorType::Rgb => 3,
            _ => 4,
        };
        assert_eq!(samples.channels, channels);
        let count = samples.width as usize * samples.height as usize * usize::from(channels);
        assert_eq!(samples.data.len(), count);
        if let Ok(rgba) = &rgba {
            assert_eq!((rgba.width, rgba.height), (samples.width, samples.height));
            assert!(expand(samples) == rgba.data, "samples and RGBA disagree");
        }
    } else {
        assert!(rgba.is_err(), "RGBA decodes, but not the samples");
    }
    if let Ok(metadata) = read_metadata(data) {
        if let Ok(info) = info {
            assert_eq!(info.orientation, metadata.orientation);
        }
        // Written once, the metadata no longer change.
        let mut options = EncodeOptions::default();
        options.metadata = metadata;
        let pixel = Samples::new(1, 1, 1, vec![0]);
        if let Ok(file) = encode_samples(&pixel, &options) {
            options.metadata = read_metadata(&file).expect("metadata that were written");
            let again = encode_samples(&pixel, &options);
            assert!(again == Ok(file), "the metadata changed");
        }
    }
});
