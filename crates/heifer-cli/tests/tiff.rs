//! TIFF inputs and outputs of the command, through the binary.

use std::path::{Path, PathBuf};
use std::process::Command;

use heifer::image_crate::HeifEncoder;
use heifer::{EncodeCodec, EncodeOptions};
use image::{DynamicImage, Rgb, Rgba};

/// EXIF data with an orientation of 6 and an empty GPS directory.
const EXIF: &[u8] = b"II*\0\x08\0\0\0\x02\0\
    \x12\x01\x03\0\x01\0\0\0\x06\0\0\0\
    \x25\x88\x04\0\x01\0\0\0\x26\0\0\0\0\0\0\0\
    \x01\0\x01\0\x02\0\x02\0\0\0N\0\0\0\0\0\0\0";

/// A new folder for one test.
fn folder(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs the command: what it prints, or its errors.
fn heifer(dir: &Path, args: &str) -> Result<String, String> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_heifer"));
    let output = command
        .current_dir(dir)
        .args(args.split(' '))
        .output()
        .unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    match output.status.success() {
        true => Ok(text(output.stdout)),
        false => Err(text(output.stderr)),
    }
}

/// Pictures of every kind that PNG files have.
fn pictures() -> [DynamicImage; 8] {
    let rgba8 = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(30, 20, |x, y| {
        Rgba([x * 8, y * 12, (x ^ y) * 5, 200 + x].map(|v| v as u8))
    }));
    let rgba16 = DynamicImage::ImageRgba16(image::ImageBuffer::from_fn(30, 20, |x, y| {
        Rgba([x * 2001, y * 3003, (x ^ y) * 999, 50_000 + x].map(|v| v as u16))
    }));
    [
        DynamicImage::ImageRgb8(rgba8.to_rgb8()),
        DynamicImage::ImageLuma8(rgba8.to_luma8()),
        DynamicImage::ImageLumaA8(rgba8.to_luma_alpha8()),
        rgba8,
        DynamicImage::ImageRgb16(rgba16.to_rgb16()),
        DynamicImage::ImageLuma16(rgba16.to_luma16()),
        DynamicImage::ImageLumaA16(rgba16.to_luma_alpha16()),
        rgba16,
    ]
}

#[test]
fn depth_channels_and_pixels_are_kept() {
    let dir = folder("tiff-pixels");
    for picture in pictures() {
        picture.save(dir.join("in.png")).unwrap();
        heifer(&dir, "in.png out.tif -f").unwrap();
        heifer(&dir, "out.tif out.png -f").unwrap();
        let back = image::open(dir.join("out.png")).unwrap();
        assert!(back == picture, "{:?} {:?}", picture.color(), back.color());
        let json = heifer(&dir, "info --json out.tif").unwrap();
        let color = format!("\"color\":\"{:?}\"", picture.color());
        assert!(json.replace(": ", ":").contains(&color), "{json}");
    }
}

/// A file whose pixels have to be turned, with the profile that `heifer` gives Display P3 images.
fn rotated(dir: &Path) -> image::RgbImage {
    let picture = pictures()[0].to_rgb8();
    let mut file = Vec::new();
    let options = EncodeOptions::new().with_codec(EncodeCodec::Tiff);
    let encoder = HeifEncoder::with_options(&mut file, options);
    picture.write_with_encoder(encoder).unwrap();
    // The library makes the orientation upright: written again as the file says.
    let samples = heifer_tiff::decode_samples(&file).unwrap();
    let mut options = heifer_tiff::EncodeOptions::default();
    options.metadata.exif = Some(EXIF.to_vec());
    let file = heifer_tiff::encode_samples(&samples, &options).unwrap();
    std::fs::write(dir.join("rotated.tif"), file).unwrap();
    image::imageops::rotate90(&picture)
}

#[test]
fn metadata_are_kept_and_photos_upright() {
    let dir = folder("tiff-metadata");
    let upright = rotated(&dir);
    let lines = heifer(&dir, "info rotated.tif").unwrap();
    assert!(
        lines.contains("20×30, 8-bit, single `TIFF` image"),
        "{lines}"
    );
    assert!(lines.contains("GPS position"), "{lines}");
    for (to, strip, gps) in [
        ("png", "", true),
        ("tif", "", true),
        ("tif", " --strip-gps", false),
        ("tif", " --strip-exif", false),
        ("webp", "", true),
    ] {
        heifer(&dir, &format!("rotated.tif out.{to} -f{strip}")).unwrap();
        heifer(&dir, &format!("out.{to} out.png -f")).unwrap();
        let image = image::open(dir.join("out.png")).unwrap().into_rgb8();
        assert!(image == upright, "{to}");
        let exif = match to {
            "png" => continue,
            _ => {
                let bytes = std::fs::read(dir.join(format!("out.{to}"))).unwrap();
                heifer::read_metadata(&bytes).unwrap()
            }
        };
        let exif = exif.exif_fields();
        assert_eq!(exif.is_some_and(|exif| exif.has_gps()), gps, "{to}{strip}");
        assert!(exif.and_then(|exif| exif.orientation()).unwrap_or(1) == 1);
    }
    heifer(&dir, "rotated.tif crop.png --region 2,3,10,9").unwrap();
    let crop = image::imageops::crop_imm(&upright, 2, 3, 10, 9).to_image();
    assert!(image::open(dir.join("crop.png")).unwrap().into_rgb8() == crop);
}

#[test]
fn colours_are_converted() {
    let dir = folder("tiff-colours");
    pictures()[4].save(dir.join("in.png")).unwrap();
    heifer(&dir, "in.png in.tif").unwrap();
    // Without a profile, the file is sRGB.
    heifer(&dir, "in.tif srgb.png --color-space srgb").unwrap();
    assert!(image::open(dir.join("srgb.png")).unwrap() == pictures()[4]);
    heifer(&dir, "in.tif p3.tif --color-space display-p3").unwrap();
    let p3 = std::fs::read(dir.join("p3.tif")).unwrap();
    assert!(heifer::read_metadata(&p3).unwrap().icc_profile.is_some());
    heifer(&dir, "p3.tif back.png --color-space srgb").unwrap();
    let back = image::open(dir.join("back.png")).unwrap().into_rgb16();
    let near = |a: &Rgb<u16>, b: &Rgb<u16>| a.0.iter().zip(b.0).all(|(a, b)| a.abs_diff(b) < 200);
    let picture = pictures()[4].to_rgb16();
    assert!(back.pixels().zip(picture.pixels()).all(|(a, b)| near(a, b)));
}

#[test]
fn big_tiff_and_long_metadata() {
    let dir = folder("tiff-big");
    let samples = heifer_tiff::SampleData::U8(vec![7; 12]);
    let samples = heifer_tiff::Samples::new(2, 2, 3, samples);
    let mut options = heifer_tiff::EncodeOptions::default();
    options.big_tiff = true;
    options.metadata.description = Some("long ".repeat(20_000));
    let file = heifer_tiff::encode_samples(&samples, &options).unwrap();
    std::fs::write(dir.join("big.tif"), file).unwrap();
    // A segment of a JPEG file is shorter than its EXIF data.
    for name in ["big.jpg", "big.png", "big.heic"] {
        heifer(&dir, &format!("big.tif {name}")).unwrap();
    }
    let jpeg = image::open(dir.join("big.jpg")).unwrap();
    assert_eq!((jpeg.width(), jpeg.height()), (2, 2));
}

#[test]
fn frames_are_written() {
    let dir = folder("tiff-frames");
    let frames = [[200, 0, 0, 255], [0, 0, 200, 255]];
    let frames = frames.map(|color| heifer::Image::filled(16, 16, 8, color));
    let options = EncodeOptions::new().with_format(heifer::EncodeFormat::Lossless);
    let sequence = heifer::encode_sequence(&frames, &[0.1, 0.1], &options).unwrap();
    std::fs::write(dir.join("in.heics"), sequence).unwrap();
    heifer(&dir, "in.heics out.tiff --frames").unwrap();
    for (name, frame) in ["out-001.tiff", "out-002.tiff"].iter().zip(&frames) {
        let file = std::fs::read(dir.join(name)).unwrap();
        assert_eq!(&heifer::decode(&file).unwrap(), frame);
    }
}

#[test]
fn options_of_other_formats_are_refused() {
    let dir = folder("tiff-options");
    pictures()[0].save(dir.join("in.png")).unwrap();
    for option in ["--lossless", "--speed fast", "--max-size 1M"] {
        heifer(&dir, &format!("in.png out.tif {option}")).unwrap_err();
    }
}
