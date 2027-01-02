//! WebP files written by the public encoding functions, read back with heifer and libwebp's tools.

use std::path::Path;
use std::process::Command;

#[cfg(feature = "hdr")]
use heifer::HdrImage;
use heifer::{EncodeCodec, EncodeFormat, EncodeOptions, EncodeSpeed, Error, Image, Metadata};

const LOSSY: EncodeOptions = EncodeOptions::new().with_codec(EncodeCodec::WebP);
const LOSSLESS: EncodeOptions = LOSSY.with_format(EncodeFormat::Lossless);

/// Little-endian TIFF data whose only tag is an orientation of 6.
#[cfg(feature = "metadata")]
const EXIF: &[u8] = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";

/// A textured picture, with hidden, translucent and opaque pixels if `alpha`.
fn picture(width: u32, height: u32, seed: u32, alpha: bool) -> Image {
    let pixels = (0..width * height).flat_map(|i| {
        let (x, y) = (i % width, i / width);
        let noise = i.wrapping_mul(7919) % 23;
        let a = if alpha { (x * 9 + seed) % 300 } else { 255 };
        let value = |v: u32| (v % 256) as u16;
        [
            value(x + noise + seed),
            value(y * 2 + noise),
            value(x ^ y),
            a.min(255) as u16,
        ]
    });
    Image::new(width, height, 8, alpha, pixels.collect())
}

fn bytes(image: &Image) -> Vec<u8> {
    image.to_rgba8()
}

/// What `tool` prints; `None` when it is not installed. It must accept the file.
fn run(tool: &str, args: &[&str]) -> Option<String> {
    let Ok(output) = Command::new(tool).args(args).output() else {
        eprintln!("skipped: {tool} is not installed");
        return None;
    };
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    assert!(
        output.status.success(),
        "{tool} {args:?}: {}",
        text(&output.stderr)
    );
    Some(text(&output.stdout) + &text(&output.stderr))
}

/// Writes a file for the tools, which must find it valid.
fn save(name: &str, webp: &[u8]) -> String {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&path, webp).unwrap();
    let path = path.to_str().unwrap().to_owned();
    if let Some(info) = run("webpinfo", &[&path]) {
        assert!(info.contains("No error detected"), "{info}");
    }
    path
}

fn assert_unsupported<T>(result: Result<T, Error>, message: &str) {
    match result {
        Err(Error::Unsupported(text)) => assert!(text.contains(message), "{text}"),
        Err(error) => panic!("{error}"),
        Ok(_) => panic!("accepted: {message}"),
    }
}

/// No function may write another format than the one asked for.
#[test]
fn every_function_writes_webp_or_refuses() {
    let image = picture(40, 30, 0, true);
    let (rgba, rgb) = (bytes(&image), image.to_rgb8());
    let metadata = Metadata::default();
    let frames = [image.clone(), picture(40, 30, 9, false)];
    let times = [0.1, 0.2];
    for options in [LOSSY, LOSSLESS] {
        for file in [
            heifer::encode(&image, &options),
            heifer::encode_with_metadata(&image, &metadata, &options),
            heifer::encode_rgba8(40, 30, &rgba, &options),
            heifer::encode_rgb8(40, 30, &rgb, &options),
            heifer::encode_to_size(&image, &metadata, 1 << 20, &options).map(|(file, _)| file),
            heifer::encode_sequence(&frames, &times, &options),
            heifer::encode_sequence_with_metadata(&frames, &times, &metadata, &options),
            heifer::encode_sequence_to_size(&frames, &times, 1 << 20, &options).map(|(f, _)| f),
        ] {
            let file = file.unwrap();
            assert!(file.starts_with(b"RIFF") && file[8..12] == *b"WEBP");
            let info = heifer::read_info(&file).unwrap();
            assert_eq!((info.width, info.height), (40, 30));
        }
        #[cfg(feature = "hdr")]
        {
            let hdr = HdrImage::new(40, 30, 4.0, vec![1.0; 40 * 30 * 3]);
            assert_unsupported(heifer::encode_hdr(&image, &hdr, &options), "HDR");
            let hdr = heifer::encode_hdr_with_metadata(&image, &hdr, &metadata, &options);
            assert_unsupported(hdr, "HDR");
        }
    }
}

#[test]
fn stills() {
    for alpha in [false, true] {
        let image = picture(203, 117, 5, alpha);
        for speed in [
            EncodeSpeed::Fast,
            EncodeSpeed::Medium,
            EncodeSpeed::Thorough,
            EncodeSpeed::Slow,
        ] {
            let lossless = heifer::encode(&image, &LOSSLESS.with_speed(speed)).unwrap();
            assert_eq!(heifer::decode(&lossless).unwrap(), image);
            let lossy = heifer::encode(&image, &LOSSY.with_speed(speed)).unwrap();
            let decoded = heifer::decode(&lossy).unwrap();
            assert_eq!(decoded.has_alpha, alpha);
            let alphas = |image: &Image| image.data.iter().skip(3).step_by(4).copied().collect();
            let (a, b): (Vec<u16>, Vec<u16>) = (alphas(&image), alphas(&decoded));
            assert_eq!(a, b);
            for (name, file) in [("lossless", &lossless), ("lossy", &lossy)] {
                let path = save(&format!("encode-{name}-{alpha}-{speed:?}.webp"), file);
                let pam = path.clone() + ".pam";
                if run("dwebp", &["-quiet", "-pam", &path, "-o", &pam]).is_some() {
                    let pixels = bytes(&heifer::decode(file).unwrap());
                    assert!(std::fs::read(pam).unwrap().ends_with(&pixels), "{path}");
                }
            }
        }
    }
    let image = picture(203, 117, 5, false);
    let size = |quality| {
        heifer::encode(&image, &LOSSY.with_quality(quality))
            .unwrap()
            .len()
    };
    assert!(size(10) < size(50) && size(50) < size(95));
    assert_eq!(size(100), size(255), "the quality is capped");
}

#[test]
fn near_lossless_stills_are_smaller_and_near() {
    let mut image = picture(203, 117, 5, true);
    let mut noise = 1u32;
    for value in &mut image.data {
        noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *value = (*value & 0xf0) + (noise >> 28) as u16;
    }
    let near = LOSSLESS.with_near_lossless(60);
    let exact = heifer::encode(&image, &LOSSLESS).unwrap();
    let file = heifer::encode(&image, &near).unwrap();
    assert!(file.len() < exact.len() * 9 / 10);
    let decoded = heifer::decode(&file).unwrap();
    for (new, old) in decoded.data.chunks(4).zip(image.data.chunks(4)) {
        assert_eq!(new[3], old[3]);
        let mut pairs = new.iter().zip(old);
        assert!(old[3] == 0 || pairs.all(|(a, b)| a.abs_diff(*b) <= 3));
    }
    // Higher levels are capped, as the quality is, and animations are exact.
    let capped = heifer::encode(&image, &near.with_near_lossless(255)).unwrap();
    assert!(capped == exact);
    let frames = std::slice::from_ref(&image);
    assert!(
        heifer::encode_sequence(frames, &[1.0], &near).unwrap()
            == heifer::encode_sequence(frames, &[1.0], &LOSSLESS).unwrap()
    );
}

/// Red lines on black, which 4:2:0 blurs: stills and animations are nearer with sharp YUV.
#[test]
fn sharp_yuv_keeps_vivid_edges() {
    let mut image = Image::filled(64, 64, 8, [0, 0, 0, 255]);
    let mut noise = 1u32;
    for (i, px) in image.data.chunks_exact_mut(4).enumerate() {
        // Without noise, the animation would be smaller lossless, and so exact.
        noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        px[..3].fill((noise >> 26) as u16);
        if (i % 64 + i / 64) % 5 == 0 {
            px[0] = 255;
        }
    }
    let error = |file: &[u8]| -> u64 {
        let decoded = heifer::decode(file).unwrap();
        let pairs = decoded.data.iter().zip(&image.data);
        pairs.map(|(a, b)| u64::from(a.abs_diff(*b)).pow(2)).sum()
    };
    let plain = LOSSY.with_quality(75);
    let sharp = plain.with_sharp_yuv(true);
    let still = |options| error(&heifer::encode(&image, options).unwrap());
    let animation = |options| {
        let frames = std::slice::from_ref(&image);
        error(&heifer::encode_sequence(frames, &[1.0], options).unwrap())
    };
    for (plain, sharp) in [
        (still(&plain), still(&sharp)),
        (animation(&plain), animation(&sharp)),
    ] {
        assert!(sharp * 10 < plain * 9, "{sharp} {plain}");
    }
}

/// An image that says it is opaque may hold any alpha.
#[test]
fn unused_alpha_is_not_written() {
    let mut image = picture(20, 20, 0, true);
    image.has_alpha = false;
    for options in [LOSSY, LOSSLESS] {
        let still = heifer::encode(&image, &options).unwrap();
        let animation =
            heifer::encode_sequence(std::slice::from_ref(&image), &[1.0], &options).unwrap();
        for file in [still, animation] {
            let decoded = heifer::decode(&file).unwrap();
            assert!(
                !decoded.has_alpha && decoded.data.iter().skip(3).step_by(4).all(|&a| a == 255)
            );
        }
    }
}

#[test]
fn deeper_images_are_reduced_to_8_bits() {
    let image = Image::filled(16, 16, 10, [1023, 512, 3, 1023]);
    let webp = heifer::encode(&image, &LOSSLESS).unwrap();
    assert_eq!(heifer::decode(&webp).unwrap().data[..4], [255, 128, 1, 255]);
    let webp = heifer::encode_sequence(&[image], &[1.0], &LOSSLESS).unwrap();
    assert_eq!(heifer::decode(&webp).unwrap().data[..4], [255, 128, 1, 255]);
}

#[cfg(feature = "metadata")]
#[test]
fn metadata_are_kept() {
    let image = picture(24, 24, 0, false);
    let metadata = Metadata::new()
        .with_exif(EXIF.to_vec())
        .with_xmp(b"<x/>".to_vec())
        .with_icc_profile(b"a profile".to_vec());
    // The profile says the colours: the code points do not matter.
    let options = LOSSLESS.with_nclx(12, 13, 0);
    let still = heifer::encode_with_metadata(&image, &metadata, &options).unwrap();
    let frames = std::slice::from_ref(&image);
    let animation = heifer::encode_sequence_with_metadata(frames, &[1.0], &metadata, &options);
    for (name, file) in [("still", still), ("animation", animation.unwrap())] {
        save(&format!("encode-metadata-{name}.webp"), &file);
        let read = heifer::read_metadata(&file).unwrap();
        assert_eq!(
            (&read.xmp, &read.icc_profile),
            (&metadata.xmp, &metadata.icc_profile)
        );
        // The pixels are upright.
        assert_eq!(read.exif_fields().unwrap().orientation(), Some(1));
        assert_eq!(heifer::decode(&file).unwrap(), image);
    }
    #[cfg(feature = "heic-encoder")]
    {
        let options = EncodeOptions::new();
        let heics = heifer::encode_sequence_with_metadata(frames, &[1.0], &metadata, &options);
        assert_unsupported(heics, "metadata in HEIC");
    }
}

#[test]
fn what_webp_cannot_hold_is_refused() {
    let image = picture(16, 16, 0, false);
    let icc = Metadata::new().with_icc_profile(b"a profile".to_vec());
    let mut iptc = Metadata::new();
    iptc.iptc = Some(vec![0x1C, 2, 0, 0, 0]);
    let mut light = Metadata::new();
    light.content_light_level = Some(heifer::ContentLightLevel::new(1000, 400));
    let none = Metadata::new();
    for (options, metadata, message) in [
        (LOSSY.with_format(EncodeFormat::Ycbcr422), &none, "4:2:2"),
        (LOSSY.with_format(EncodeFormat::Ycbcr444), &none, "4:4:4"),
        (LOSSY.with_bit_depth(10), &none, "8 bits"),
        (LOSSY.with_hdr_pq(), &icc, "8 bits"),
        (LOSSY.with_nclx(12, 13, 6), &none, "sRGB"),
        (LOSSLESS.with_nclx(9, 16, 0), &none, "sRGB"),
        (LOSSY.with_nclx(1, 1, 1), &none, "sRGB"),
        (LOSSY, &iptc, "IPTC"),
        (LOSSY, &light, "HDR"),
    ] {
        let still = heifer::encode_with_metadata(&image, metadata, &options);
        assert_unsupported(still, message);
        let frames = std::slice::from_ref(&image);
        let animation = heifer::encode_sequence_with_metadata(frames, &[1.0], metadata, &options);
        assert_unsupported(animation, message);
    }
    for (primaries, transfer) in [(1, 13), (2, 2), (1, 2)] {
        assert!(heifer::encode(&image, &LOSSY.with_nclx(primaries, transfer, 6)).is_ok());
    }
    assert!(heifer::encode(&image, &LOSSY.with_bit_depth(8)).is_ok());
    let wide = Image::filled(16384, 1, 8, [0, 0, 0, 255]);
    assert_unsupported(heifer::encode(&wide, &LOSSY), "16383");
    assert_unsupported(heifer::encode_sequence(&[wide], &[1.0], &LOSSY), "16383");
    let long = heifer::encode_sequence(&[image], &[16777.216], &LOSSY);
    assert_unsupported(long, "4.6 hours");
}

#[test]
fn animations_keep_frames_durations_and_loops() {
    let mut frames = [0, 40, 80].map(|seed| picture(61, 45, seed, true)).to_vec();
    // Lossless animations do not keep the colours of hidden pixels.
    for frame in &mut frames {
        for pixel in frame.data.chunks_exact_mut(4).filter(|p| p[3] == 0) {
            pixel.fill(0);
        }
    }
    let durations = [0.04, 0.5, 1.25];
    for loops in [0, 1, 7] {
        let options = LOSSLESS.with_loop_count(loops);
        let webp = heifer::encode_sequence(&frames, &durations, &options).unwrap();
        let info = heifer::read_sequence(&webp).unwrap().unwrap();
        assert_eq!((info.loop_count, info.repeats_forever), (loops, loops == 0));
        let read: Vec<f64> = info.frames.iter().map(|f| f.duration).collect();
        assert_eq!(read, durations);
        let decoded: Vec<Image> = heifer::decode_sequence(&webp)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(decoded, frames);
        let path = save(&format!("encode-loops-{loops}.webp"), &webp);
        if let Some(info) = run("webpmux", &["-info", &path]) {
            assert!(info.contains(&format!("Loop Count : {loops}\n")), "{info}");
            assert!(info.contains("Number of frames: 3"), "{info}");
        }
    }
    let lossy = heifer::encode_sequence(&frames, &durations, &LOSSY).unwrap();
    save("encode-lossy-animation.webp", &lossy);
    let info = heifer::read_sequence(&lossy).unwrap().unwrap();
    assert_eq!((info.frames.len(), info.loop_count), (3, 0));

    // The same picture again only lasts longer, and one frame is still an animation.
    let same = [frames[0].clone(), frames[0].clone()];
    let webp = heifer::encode_sequence(&same, &[0.1, 0.2], &LOSSLESS).unwrap();
    let info = heifer::read_sequence(&webp).unwrap().unwrap();
    assert_eq!(info.frames.len(), 1);
    assert!((info.duration() - 0.3).abs() < 1e-9);

    #[cfg(feature = "heic-encoder")]
    {
        // HEIC sequences do not say how many times to play.
        let heics = heifer::encode_sequence(&frames, &durations, &EncodeOptions::new()).unwrap();
        let info = heifer::read_sequence(&heics).unwrap().unwrap();
        assert_eq!((info.loop_count, info.repeats_forever), (1, false));
    }
}

#[test]
fn threads_do_not_change_files() {
    let frames = [0, 30, 60, 61].map(|seed| picture(333, 222, seed, true));
    let durations = [0.1; 4];
    for options in [LOSSY, LOSSLESS] {
        let files = [1, 2, 0].map(|threads| {
            let options = options.with_max_threads(threads);
            let still = heifer::encode(&frames[0], &options).unwrap();
            (
                still,
                heifer::encode_sequence(&frames, &durations, &options).unwrap(),
            )
        });
        assert!(files[0] == files[1] && files[0] == files[2]);
    }
}

#[test]
fn files_fit_in_a_size() {
    let image = picture(160, 120, 0, false);
    let encode = |quality| heifer::encode(&image, &LOSSY.with_quality(quality)).unwrap();
    // Sizes that only the lowest qualities reach.
    for quality in [0, 3, 40, 90] {
        let max = encode(quality).len();
        let (file, chosen) = heifer::encode_to_size(&image, &Metadata::new(), max, &LOSSY).unwrap();
        assert!(
            file.len() <= max && file == encode(chosen),
            "{quality}: {chosen}"
        );
        assert!(
            heifer::encode_sequence_to_size(std::slice::from_ref(&image), &[1.0], max + 60, &LOSSY)
                .is_ok()
        );
    }
    let refused = heifer::encode_to_size(&image, &Metadata::new(), 20, &LOSSY);
    assert_unsupported(refused, "even at quality 0");
}

#[cfg(feature = "image")]
#[test]
fn image_encoder_writes_webp() {
    use heifer::image_crate::HeifEncoder;
    let image = picture(31, 17, 0, true);
    let buffer = image::RgbaImage::from_raw(31, 17, bytes(&image)).unwrap();
    let mut webp = Vec::new();
    let encoder = HeifEncoder::with_options(&mut webp, LOSSLESS);
    buffer.write_with_encoder(encoder).unwrap();
    assert_eq!(
        heifer::decode_rgba8(&webp, &heifer::Options::default())
            .unwrap()
            .data,
        bytes(&image)
    );
    let deep = image::DynamicImage::ImageRgba8(buffer).into_rgba16();
    let mut webp = Vec::new();
    deep.write_with_encoder(HeifEncoder::with_options(&mut webp, LOSSLESS))
        .unwrap();
    assert_eq!(heifer::decode(&webp).unwrap(), image);
}
