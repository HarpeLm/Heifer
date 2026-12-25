//! JPEG encoding of arbitrary small images with arbitrary options: must never panic, the file must
//! not depend on the threads, and must decode to the size, the metadata and, where chroma is not
//! halved, pixels as near as its quantization allows.
#![no_main]
use heifer_jpeg::{
    ChromaSampling, ColorType, Density, DensityUnit, EncodeOptions, Error, Samples, decode_samples,
    encode_samples, read_info, read_metadata,
};
use libfuzzer_sys::fuzz_target;

/// The quantization steps of luma, then those of chroma, if there is any.
fn steps(file: &[u8]) -> Vec<Vec<f64>> {
    let mut tables = vec![Vec::new(); 4];
    let mut at = 2;
    loop {
        let marker = file[at + 1];
        let length = usize::from(u16::from_be_bytes([file[at + 2], file[at + 3]]));
        let segment = &file[at + 4..at + 2 + length];
        at += 2 + length;
        match marker {
            0xDB => {
                for table in segment.chunks_exact(65) {
                    assert!(table[0] < 4, "8-bit steps");
                    let values = table[1..].iter().map(|&step| f64::from(step));
                    tables[usize::from(table[0])] = values.collect();
                }
            }
            0xC0 | 0xC2 => {
                let components = segment[6..].chunks_exact(3).take(2);
                return components
                    .map(|component| tables[usize::from(component[2])].clone())
                    .collect();
            }
            _ => {}
        }
    }
}

/// The largest root mean square of the error in a component. That of the coefficients is that of
/// the samples (the transform keeps it), and each one is at most half a step from its value.
fn worst(steps: &[f64], blocks: usize, pixels: usize) -> f64 {
    let squares: f64 = steps.iter().map(|step| step * step / 4.0).sum();
    // Rounding of the samples, before and after.
    (squares * blocks as f64 / pixels as f64).sqrt() + 1.5
}

fuzz_target!(|data: &[u8]| {
    let [w, h, quality, flags, extra, pixels @ ..] = data else {
        return;
    };
    if pixels.is_empty() {
        return;
    }
    // Long ones too, in a bounded area.
    let width = u32::from(*w) + 1;
    let height = u32::from(*h) % (4096 / width) + 1;
    let channels = if flags & 1 == 0 { 3 } else { 1 };
    let mut options = EncodeOptions::default();
    // Those over 100 are no quality, but must give an error or a file.
    options.quality = quality % 104;
    options.progressive = flags & 2 != 0;
    options.optimize = flags & 4 != 0;
    options.sampling = match flags >> 3 & 3 {
        0 => ChromaSampling::Yuv420,
        1 => ChromaSampling::Yuv422,
        _ => ChromaSampling::Yuv444,
    };
    let metadata = &mut options.metadata;
    if flags & 32 != 0 {
        // The profile must be of the same kind as the image.
        let space = if channels == 1 { b"GRAY" } else { b"RGB " };
        metadata.icc = Some([&[0; 16], &space[..], &[0; 109], pixels].concat());
        metadata.exif = Some([b"II*\0", pixels].concat());
        metadata.density = Some(Density {
            x: u16::from(*w) + 1,
            y: u16::from(*h) * 257 + 1 - u16::from(*h == 255),
            unit: [DensityUnit::Aspect, DensityUnit::Inch][usize::from(h & 1)],
        });
    }
    // XMP packets are text.
    let text = || pixels.iter().map(|&byte| byte % 95 + 32).collect();
    if flags & 64 != 0 {
        metadata.xmp = Some(text());
        metadata.iptc = Some([b"\x1c", pixels].concat());
    }
    if flags & 128 != 0 {
        metadata.extended_xmp = Some(text());
    }

    // Raw samples, runs of them, extreme ones, or shades with some noise.
    let count = (width * height) as usize * usize::from(channels);
    let run = usize::from(extra >> 4) + 1;
    let raw = |index: usize| pixels[index % pixels.len()];
    let sample = |index: usize| match extra & 3 {
        0 => raw(index),
        1 => raw(index / run),
        2 => (raw(index / run) & 1) * 255,
        _ => ((index * run >> 3) as u8).wrapping_add(raw(index) & 7),
    };
    let image = Samples::new(width, height, channels, (0..count).map(sample).collect());

    options.max_threads = 1;
    let file = encode_samples(&image, &options);
    for threads in [2, 0] {
        options.max_threads = threads;
        let other = encode_samples(&image, &options) == file;
        assert!(other, "the file depends on the threads");
    }
    let file = match file {
        Ok(file) => file,
        Err(Error::InvalidInput(_)) => {
            // An extended part needs a packet that names it, or none.
            assert!(
                flags & 192 == 192 || !(1..=100).contains(&options.quality),
                "a valid image must encode"
            );
            return;
        }
        Err(error) => panic!("{error}"),
    };

    let info = read_info(&file).expect("a description");
    assert_eq!((info.width, info.height), (width, height));
    assert_eq!(info.progressive, options.progressive);
    let color = if channels == 1 {
        ColorType::Gray
    } else {
        ColorType::YCbCr
    };
    assert_eq!(info.color_type, color);
    let read = read_metadata(&file).expect("metadata");
    let written = &options.metadata;
    assert_eq!(read.icc, written.icc);
    assert_eq!(read.exif, written.exif);
    assert_eq!(read.extended_xmp, written.extended_xmp);
    if written.extended_xmp.is_none() {
        assert_eq!(read.xmp, written.xmp);
    }
    assert_eq!(read.iptc, written.iptc);
    if written.density.is_some() {
        assert_eq!(read.density, written.density);
    }

    let decoded = decode_samples(&file).expect("the file decodes");
    assert_eq!((decoded.width, decoded.height), (width, height));
    assert_eq!(decoded.channels, channels);
    if channels == 3 && options.sampling != ChromaSampling::Yuv444 {
        return;
    }
    let pixels = (width * height) as usize;
    let blocks = (width.div_ceil(8) * height.div_ceil(8)) as usize;
    let errors: Vec<f64> = steps(&file)
        .iter()
        .map(|steps| worst(steps, blocks, pixels))
        .collect();
    // Blue is Y + 1.772 Cb, the channel with the largest factor.
    let limit = errors[0] + errors.get(1).map_or(0.0, |chroma| chroma * 1.772);
    for channel in 0..usize::from(channels) {
        let pairs = image.data.iter().zip(&decoded.data).skip(channel);
        let squares: f64 = pairs
            .step_by(channels.into())
            .map(|(a, b)| f64::from(a.abs_diff(*b)).powi(2))
            .sum();
        let error = (squares / pixels as f64).sqrt();
        assert!(error <= limit, "an error of {error}, over {limit}");
    }
});
