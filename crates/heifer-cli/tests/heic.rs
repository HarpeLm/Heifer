//! What the command keeps of the metadata and of the gain map of HEIC files, through the binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use heifer::{EncodeOptions, Exif, Image};
use heifer_isobmff::{MetadataAction, MetadataUpdate};
use image::{ImageDecoder, ImageReader};

/// A new folder for one test.
fn folder(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn heifer(dir: &Path, args: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_heifer"));
    command.current_dir(dir).args(args.split(' '));
    command.output().unwrap()
}

/// Runs the command, which must succeed, and gives its error messages.
fn run(dir: &Path, args: &str) -> String {
    let output = heifer(dir, args);
    let errors = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{args}: {errors}");
    errors
}

/// EXIF data with an orientation of 6 and a manufacturer, at the end of the data.
fn exif() -> Vec<u8> {
    let mut exif = b"II*\0\x08\0\0\0\x02\0".to_vec();
    exif.extend(b"\x0F\x01\x02\0\x06\0\0\0\x26\0\0\0");
    exif.extend(b"\x12\x01\x03\0\x01\0\0\0\x06\0\0\0");
    exif.extend(b"\0\0\0\0Maker\0");
    exif
}

/// A small HEIC file whose EXIF item is `item`, as stored.
fn heic(item: &[u8]) -> Vec<u8> {
    let image = Image::filled(64, 48, 8, [200, 100, 50, 255]);
    let bytes = heifer::encode(&image, &EncodeOptions::default()).unwrap();
    let update = MetadataUpdate::new().with_exif(MetadataAction::Replace(item));
    heifer_isobmff::remux_metadata(&bytes, &update).unwrap()
}

/// The EXIF data of an output.
fn exif_of(path: &Path) -> Option<Vec<u8>> {
    let reader = ImageReader::open(path).unwrap();
    let mut decoder = reader.into_decoder().unwrap();
    decoder.exif_metadata().unwrap()
}

#[test]
fn upright_pixels_never_come_with_an_orientation() {
    let dir = folder("heic-orientation");
    std::fs::write(dir.join("in.heic"), heic(&[&[0; 4], &exif()[..]].concat())).unwrap();
    for options in [
        "",
        " --color-space srgb",
        " --color-space display-p3",
        " --tone-map soft",
        " --tone-map aces --color-space display-p3",
    ] {
        run(&dir, &format!("in.heic out.png --force{options}"));
        let exif = exif_of(&dir.join("out.png")).unwrap();
        let exif = Exif::parse(&exif).unwrap();
        assert_eq!(exif.orientation(), Some(1), "{options}");
        assert_eq!(exif.make(), Some("Maker"), "{options}");
    }
}

#[test]
fn partial_converts_truncated_photos() {
    let dir = folder("heic-partial");
    let options = EncodeOptions::default().with_speed(heifer::EncodeSpeed::Fastest);
    let image = Image::filled(2600, 600, 8, [200, 100, 50, 255]);
    let mut bytes = heifer::encode(&image, &options).unwrap();
    std::fs::write(dir.join("whole.heic"), &bytes).unwrap();
    // The data of the first tile go past the end of the file.
    let iloc = bytes.windows(4).position(|w| w == b"iloc").unwrap();
    bytes[iloc + 22..iloc + 26].copy_from_slice(&0x7FFF_FFFF_u32.to_be_bytes());
    std::fs::write(dir.join("cut.heic"), &bytes).unwrap();

    run(&dir, "whole.heic whole.png");
    let output = heifer(&dir, "whole.heic same.png --partial");
    assert!(output.status.success() && output.stderr.is_empty());
    let png = |name: &str| std::fs::read(dir.join(name)).unwrap();
    assert!(png("whole.png") == png("same.png"));

    assert!(!heifer(&dir, "cut.heic cut.png").status.success());
    let output = heifer(&dir, "cut.heic cut.png --partial");
    assert!(output.status.success());
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.contains("incomplete image, 1 damaged"), "{message}");
    assert!(png("cut.png") != png("whole.png"));
    assert!(
        !heifer(&dir, "cut.heic a.png --partial --tone-map soft")
            .status
            .success()
    );
}

#[test]
fn exif_data_with_padding_fits_in_a_jpeg() {
    let dir = folder("heic-exif-padding");
    let convert = |item: &[u8]| {
        std::fs::write(dir.join("in.heic"), heic(item)).unwrap();
        let errors = run(&dir, "in.heic out.jpg --force");
        (exif_of(&dir.join("out.jpg")), errors)
    };

    // Xiaomi: an APP1 segment, then other data.
    let tiff = exif();
    let mut item = vec![0, 0, 0, 10, 0xFF, 0xE1, 0, 8 + tiff.len() as u8];
    item.extend(b"Exif\0\0");
    item.extend(&tiff);
    item.resize(100_000, 0xAA);
    let (exif, errors) = convert(&item);
    assert_eq!(exif.unwrap().len(), tiff.len());
    assert_eq!(errors, "");

    // Sony: data that no tag refers to.
    let mut item = [&[0; 4], &tiff[..]].concat();
    item.resize(100_000, 0xAA);
    let (exif, errors) = convert(&item);
    let exif = exif.unwrap();
    assert_eq!(Exif::parse(&exif).unwrap().make(), Some("Maker"));
    assert_eq!(errors, "");

    // A tag that does need them all.
    item[4 + 14..4 + 18].copy_from_slice(&90_000u32.to_le_bytes());
    let (exif, errors) = convert(&item);
    assert_eq!(exif, None);
    assert!(errors.contains("too long for JPEG"), "{errors}");
}

#[test]
fn iso_gain_maps_are_written() {
    let dir = folder("heic-gain-map");
    let base = Image::filled(64, 48, 8, [128, 128, 128, 255]);
    // As bright as the base on the left, brighter on the right.
    let light = |i: usize| if i % 64 < 32 { 0.2158 } else { 0.8632 };
    let data = (0..64 * 48).flat_map(|i| [light(i); 3]).collect();
    let hdr = heifer::HdrImage::new(64, 48, 4.0, data);
    let bytes = heifer::encode_hdr(&base, &hdr, &EncodeOptions::default()).unwrap();
    std::fs::write(dir.join("in.heic"), bytes).unwrap();

    run(&dir, "in.heic out.png --gain-map");
    let map = image::open(dir.join("out.gain-map.png")).unwrap();
    assert_eq!(map.color(), image::ColorType::L16);
    let map = map.into_luma16();
    let (left, right) = (map[(1, 1)].0[0], map[(map.width() - 2, 1)].0[0]);
    assert!(left < 6000 && right > 60000, "{left} {right}");

    // It is not written over without --force, and nothing else is found in a plain file.
    std::fs::remove_file(dir.join("out.png")).unwrap();
    let output = heifer(&dir, "in.heic out.png --gain-map");
    let errors = String::from_utf8(output.stderr).unwrap();
    assert!(
        !output.status.success() && errors.contains("exists"),
        "{errors}"
    );
    std::fs::write(dir.join("plain.heic"), heic(&[])).unwrap();
    let output = heifer(&dir, "plain.heic plain.png --gain-map");
    let errors = String::from_utf8(output.stderr).unwrap();
    assert!(errors.contains("no HDR gain map"), "{errors}");
}

#[test]
fn lossless_16_bit_images_are_not_reduced_silently() {
    let dir = folder("heic-lossless-16");
    let save = |name: &str, sample: fn(u32) -> u16| {
        let pixel = |x, y| image::Rgb([x, y, x + y].map(sample));
        let img = image::ImageBuffer::from_fn(40, 30, pixel);
        img.save(dir.join(name)).unwrap();
        img
    };
    let deep = save("deep.png", |v| (v * 901) as u16);
    let widened = save("widened.png", |v| ((v * 14 * 65535 + 511) / 1023) as u16);

    for args in [
        "deep.png out.heic --lossless",
        "deep.png deep.png out.heics --lossless",
    ] {
        let output = heifer(&dir, args);
        let errors = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{args}");
        assert!(errors.contains("a bit depth of 10"), "{errors}");
        assert!(!dir.join("out.heic").exists() && !dir.join("out.heics").exists());
        // What it says to do works.
        run(&dir, &format!("{args} --bit-depth 10 --force"));
        let written = args
            .split(' ')
            .find(|name| name.starts_with("out"))
            .unwrap();
        std::fs::remove_file(dir.join(written)).unwrap();
    }
    run(&dir, "deep.png out.tif");
    let tiff = heifer::decode(&std::fs::read(dir.join("out.tif")).unwrap()).unwrap();
    let samples = tiff.data.chunks_exact(4).flat_map(|p| &p[..3]);
    assert!(samples.eq(deep.as_raw()));

    // The samples of a 10-bit image, which `image` widens to 16, lose nothing.
    run(&dir, "widened.png out.heic --lossless");
    run(&dir, "out.heic back.png");
    assert_eq!(
        image::open(dir.join("back.png")).unwrap().into_rgb16(),
        widened
    );
    run(&dir, "widened.png widened.png out.heics --lossless");
    let bytes = std::fs::read(dir.join("out.heics")).unwrap();
    let frame = heifer::decode_sequence_frame(&bytes, 1).unwrap();
    let still = heifer::decode(&std::fs::read(dir.join("out.heic")).unwrap()).unwrap();
    assert_eq!(frame.data, still.data);
}

#[test]
fn bit_depths_are_for_heic_and_avif() {
    let dir = folder("heic-bit-depth");
    let img = image::RgbImage::from_pixel(32, 32, image::Rgb([10, 200, 90]));
    img.save(dir.join("in.png")).unwrap();
    for (output, depth) in [
        ("a.heic", 8),
        ("b.heic", 10),
        ("c.avif", 12),
        ("d.avis", 10),
    ] {
        let args = if output == "d.avis" {
            "in.png in.png"
        } else {
            "in.png"
        };
        run(&dir, &format!("{args} {output} --bit-depth {depth}"));
        let info = heifer::read_info(&std::fs::read(dir.join(output)).unwrap()).unwrap();
        assert_eq!(info.bit_depth, depth, "{output}");
    }
    for args in [
        "e.heic --bit-depth 12",
        "e.jpg --bit-depth 8",
        "e.heic --bit-depth 9",
    ] {
        assert!(
            !heifer(&dir, &format!("in.png {args}")).status.success(),
            "{args}"
        );
    }
}

/// A lossless 10-bit sequence of two frames, whose samples do not fit in 8 bits.
fn deep_sequence(dir: &Path) -> Vec<Image> {
    let frames = [0u32, 300].map(|shift| {
        let samples = (0..32 * 32).flat_map(|i| {
            let (x, y) = (i % 32, i / 32);
            [x * 33 + shift, y * 29 + 3, x * y + shift, 1023].map(|v| (v % 1024) as u16)
        });
        Image::new(32, 32, 10, false, samples.collect())
    });
    let options = EncodeOptions::default().with_format(heifer::EncodeFormat::Lossless);
    let bytes = heifer::encode_sequence(&frames, &[0.5, 0.25], &options).unwrap();
    std::fs::write(dir.join("deep.heics"), bytes).unwrap();
    frames.into()
}

#[test]
fn lossless_sequences_keep_every_bit() {
    let dir = folder("heic-deep-sequence");
    let expected = deep_sequence(&dir);
    for args in [
        "out.heics --lossless",
        "ten.heics --lossless --bit-depth 10",
        "out.avis --lossless",
    ] {
        run(&dir, &format!("deep.heics {args}"));
        let bytes = std::fs::read(dir.join(args.split(' ').next().unwrap())).unwrap();
        let frames: Result<Vec<_>, _> = heifer::decode_sequence(&bytes).unwrap().collect();
        assert!(frames.unwrap() == expected, "{args}");
        let sequence = heifer::read_sequence(&bytes).unwrap().unwrap();
        let durations = sequence.frames.iter().map(|f| f.duration);
        assert!(durations.eq([0.5, 0.25]), "{args}");
    }
    // The depth is also kept without --lossless, but WebP has 8 bits.
    run(&dir, "deep.heics lossy.heics");
    let lossy = std::fs::read(dir.join("lossy.heics")).unwrap();
    assert_eq!(
        heifer::decode_sequence_frame(&lossy, 0).unwrap().bit_depth,
        10
    );
    let output = heifer(&dir, "deep.heics out.webp --frames --lossless");
    let errors = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success() && errors.contains("8 bits"));
    run(&dir, "deep.heics out.webp --frames");
    let webp = std::fs::read(dir.join("out.webp")).unwrap();
    let frame = heifer::decode_sequence_frame(&webp, 1).unwrap();
    assert!(frame.to_rgba8() == expected[1].to_rgba8());
}

#[test]
fn regions_apply_to_every_frame() {
    let dir = folder("heic-frames-region");
    deep_sequence(&dir);
    run(&dir, "deep.heics all.png --frames --region 4,6,8,10");
    for frame in 0..2 {
        let one = format!("one{frame}.png");
        run(
            &dir,
            &format!("deep.heics {one} --frame {frame} --region 4,6,8,10"),
        );
        let all = image::open(dir.join(format!("all-00{}.png", frame + 1))).unwrap();
        assert_eq!((all.width(), all.height()), (8, 10));
        assert!(all == image::open(dir.join(one)).unwrap());
    }
    // What would be ignored is refused, before anything is written.
    for args in [
        "no.png --frames --region 32,0,8,8",
        "no.png --frames --color-space display-p3",
        "no.png --frames --frame 1",
        "no.png --frame 0 --color-space display-p3",
        "no.png --frame 0 --tone-map soft",
        "no.gif --frames --region 0,0,8,8",
        "no.webp --frames --region 0,0,8,8",
        "no.heics --region 0,0,8,8",
        "no.avis --color-space srgb",
    ] {
        let output = heifer(&dir, &format!("deep.heics {args}"));
        assert!(!output.status.success(), "{args}");
    }
    let mut names = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path());
    assert!(names.all(|path| {
        !path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("no")
    }));
}

#[test]
fn neighbours_are_never_used_as_temporary_files() {
    let dir = folder("heic-partial-neighbour");
    deep_sequence(&dir);
    std::fs::write(
        dir.join("photo.heic"),
        heic(&[&[0; 4], &exif()[..]].concat()),
    )
    .unwrap();
    std::fs::write(dir.join("broken.heics"), b"\0\0\0\x18ftypheic").unwrap();
    std::fs::write(dir.join("photo.partial"), "mine").unwrap();
    for (args, works) in [
        ("photo.heic photo.jpg", true),
        ("remux photo.heic photo.heif --strip-exif", true),
        ("deep.heics photo.gif --frames", true),
        ("deep.heics photo.apng --frames", true),
        ("deep.heics photo.heics", true),
        ("photo.heic photo.xyz", false),
        ("photo.heic photo.avif -s 1", false),
        ("broken.heics photo.webp --frames", false),
    ] {
        assert_eq!(heifer(&dir, args).status.success(), works, "{args}");
        assert_eq!(std::fs::read(dir.join("photo.partial")).unwrap(), b"mine");
    }
    let names = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path());
    let partial = names.filter(|p| p.extension().is_some_and(|e| e == "partial"));
    assert_eq!(partial.count(), 1);
}
