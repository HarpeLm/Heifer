//! WebP inputs of the command, through the binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use image::codecs::webp::WebPEncoder;
use image::{DynamicImage, ImageEncoder, Rgba, RgbaImage};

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

/// Runs the command, which must succeed, and gives what it prints.
fn run(dir: &Path, args: &str) -> String {
    let output = heifer(dir, args);
    let errors = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{args}: {errors}");
    String::from_utf8(output.stdout).unwrap()
}

fn error(dir: &Path, args: &str) -> String {
    let output = heifer(dir, args);
    assert!(!output.status.success(), "{args}");
    String::from_utf8(output.stderr).unwrap()
}

fn picture(seed: u8, alpha: bool) -> RgbaImage {
    RgbaImage::from_fn(30, 20, |x, y| {
        let (x, y) = (x as u8, y as u8);
        let a = if alpha { x * 8 } else { 255 };
        Rgba([x * 8 + seed, y * 12, (x ^ y) * 5 + seed, a])
    })
}

/// A lossless file, with an EXIF orientation if it is not 0.
fn webp(image: &RgbaImage, orientation: u8) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = WebPEncoder::new_lossless(&mut bytes);
    if orientation > 0 {
        let mut exif = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
        exif.extend([orientation, 0, 0, 0, 0, 0, 0, 0]);
        encoder.set_exif_metadata(exif).unwrap();
    }
    let opaque = image.pixels().all(|p| p.0[3] == 255);
    let mut image = DynamicImage::ImageRgba8(image.clone());
    if opaque {
        image = DynamicImage::ImageRgb8(image.into_rgb8());
    }
    image.write_with_encoder(encoder).unwrap();
    bytes
}

fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    out.resize(out.len().next_multiple_of(2), 0);
    out
}

/// An animation of whole frames, of 80 ms each, with an EXIF orientation of 6 if `rotated`.
fn animation(frames: &[RgbaImage], rotated: bool) -> Vec<u8> {
    let flags = if rotated { 0x0A } else { 0x02 };
    let mut body = b"WEBP".to_vec();
    body.extend(chunk(b"VP8X", &[flags, 0, 0, 0, 29, 0, 0, 19, 0, 0]));
    body.extend(chunk(b"ANIM", &[0; 6]));
    for frame in frames {
        let mut data = vec![0, 0, 0, 0, 0, 0, 29, 0, 0, 19, 0, 0, 80, 0, 0, 2];
        // The image chunk of a file without metadata comes after its 12-byte header.
        data.extend(&webp(frame, 0)[12..]);
        body.extend(chunk(b"ANMF", &data));
    }
    if rotated {
        let exif = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        body.extend(chunk(b"EXIF", exif));
    }
    chunk(b"RIFF", &body)
}

fn open(path: PathBuf) -> RgbaImage {
    image::open(path).unwrap().into_rgba8()
}

#[test]
fn stills_convert_upright() {
    let dir = folder("webp-stills");
    let (opaque, alpha) = (picture(0, false), picture(3, true));
    std::fs::write(dir.join("opaque.webp"), webp(&opaque, 0)).unwrap();
    std::fs::write(dir.join("alpha.webp"), webp(&alpha, 0)).unwrap();
    std::fs::write(dir.join("rotated.webp"), webp(&opaque, 6)).unwrap();
    let upright = image::imageops::rotate90(&opaque);
    for (name, expected) in [
        ("opaque", &opaque),
        ("alpha", &alpha),
        ("rotated", &upright),
    ] {
        run(&dir, &format!("{name}.webp {name}.png"));
        assert!(&open(dir.join(format!("{name}.png"))) == expected, "{name}");
        // Files without a profile are sRGB.
        run(
            &dir,
            &format!("{name}.webp {name}-srgb.png --color-space srgb"),
        );
        assert!(
            &open(dir.join(format!("{name}-srgb.png"))) == expected,
            "{name}"
        );
        run(
            &dir,
            &format!("{name}.webp {name}-crop.png --region 2,3,10,9"),
        );
        let crop = image::imageops::crop_imm(expected, 2, 3, 10, 9).to_image();
        assert!(open(dir.join(format!("{name}-crop.png"))) == crop, "{name}");
    }
    // The kept EXIF data do not rotate the picture again.
    run(&dir, "rotated.webp again.webp");
    let bytes = std::fs::read(dir.join("again.webp")).unwrap();
    let exif = heifer::read_metadata(&bytes).unwrap();
    assert!(
        exif.exif_fields()
            .unwrap()
            .orientation()
            .is_none_or(|o| o == 1)
    );
    assert!(open(dir.join("again.webp")) == upright);
    run(&dir, "rotated.webp lossless.heic --lossless");
    let heic = std::fs::read(dir.join("lossless.heic")).unwrap();
    assert!(heifer::decode(&heic).unwrap().to_rgba8() == *upright.as_raw());

    run(&dir, "rotated.webp p3.png --color-space display-p3");
    let p3 = open(dir.join("p3.png"));
    assert!(p3.dimensions() == (20, 30) && p3 != upright);

    let info = run(&dir, "info rotated.webp alpha.webp");
    assert!(info.contains("20×30, 8-bit, single `VP8L` image"), "{info}");
    assert!(info.contains("metadata: EXIF"), "{info}");
    assert!(info.contains("30×20, 8-bit, alpha"), "{info}");
    let info = run(&dir, "info --json rotated.webp");
    for field in [r#""width":20"#, r#""codec":"VP8L""#, r#""color":"Rgb8""#] {
        let compact: String = info.split_whitespace().collect();
        assert!(compact.contains(field), "{field} in {info}");
    }
}

#[test]
fn animations_keep_every_frame() {
    let dir = folder("webp-animations");
    let frames = [0, 20, 7].map(|seed| picture(seed, false));
    std::fs::write(dir.join("a.webp"), animation(&frames, false)).unwrap();
    std::fs::write(dir.join("rotated.webp"), animation(&frames, true)).unwrap();
    for name in ["a", "rotated"] {
        let upright = |image: &RgbaImage| match name {
            "a" => image.clone(),
            _ => image::imageops::rotate90(image),
        };
        let printed = run(&dir, &format!("{name}.webp {name}.png"));
        assert!(printed.contains("image sequence of 3 frames"), "{printed}");
        assert!(open(dir.join(format!("{name}.png"))) == upright(&frames[0]));
        run(&dir, &format!("{name}.webp {name}-one.png --frame 1"));
        assert!(open(dir.join(format!("{name}-one.png"))) == upright(&frames[1]));
        run(&dir, &format!("{name}.webp {name}-all.png --frames"));
        run(&dir, &format!("{name}.webp {name}.heics --lossless"));
        let heics = std::fs::read(dir.join(format!("{name}.heics"))).unwrap();
        let mut sequence = heifer::decode_sequence(&heics).unwrap();
        for (i, frame) in frames.iter().enumerate() {
            let path = dir.join(format!("{name}-all-{:03}.png", i + 1));
            assert!(open(path) == upright(frame), "{name} {i}");
            let coded = sequence.next().unwrap().unwrap().to_rgba8();
            assert!(coded == *upright(frame).as_raw(), "{name} {i}");
        }
        let info = heifer::read_sequence(&heics).unwrap().unwrap();
        assert!((info.duration() - 0.24).abs() < 0.001);
        run(&dir, &format!("{name}.webp {name}.apng --frames"));
        run(&dir, &format!("{name}.webp {name}.gif --frames"));
        let first = open(dir.join(format!("{name}.gif")));
        assert_eq!(first.dimensions(), upright(&frames[0]).dimensions());
    }
    let info = run(&dir, "info a.webp");
    assert!(
        info.contains("image sequence: 3 frames 30×20, 0.24 s"),
        "{info}"
    );
    assert!(error(&dir, "a.webp b.png --frame 3").contains("out of range"));
}

#[test]
fn folders_give_their_webp_files_except_to_webp() {
    let dir = folder("webp-folders");
    std::fs::create_dir(dir.join("in")).unwrap();
    let file = webp(&picture(0, false), 0);
    std::fs::write(dir.join("in/a.webp"), &file).unwrap();
    std::fs::write(dir.join("in/b.WEBP"), &file).unwrap();
    run(&dir, "in --to png -o out");
    assert!(dir.join("out/a.png").exists() && dir.join("out/b.png").exists());
    run(&dir, "in/*.webp --to jpg -o out");
    assert!(dir.join("out/a.jpg").exists());
    // They may be the outputs of the same command run before.
    assert!(error(&dir, "in --to webp --force").contains("no file matches"));
    assert_eq!(std::fs::read(dir.join("in/a.webp")).unwrap(), file);
}

#[test]
fn clear_errors() {
    let dir = folder("webp-errors");
    let file = webp(&picture(0, false), 0);
    std::fs::write(dir.join("a.webp"), &file).unwrap();
    std::fs::write(dir.join("cut.webp"), &file[..file.len() - 9]).unwrap();
    // The words of heifer, not of the decoder of the `image` crate.
    assert!(error(&dir, "cut.webp out.png").contains("WebP: unexpected end of data"));
    assert!(error(&dir, "a.webp out.png --tone-map soft").contains("--tone-map only applies"));
    assert!(error(&dir, "a.webp out.png --depth").contains("only be extracted from HEIC"));
    assert!(error(&dir, "a.webp out.heics").contains("not an animation"));
    assert!(error(&dir, "a.webp out.png --frames").contains("no image sequence"));
    assert!(error(&dir, "remux a.webp out.webp").contains("`remux` only supports"));
    picture(0, false).save(dir.join("a.png")).unwrap();
    std::fs::rename(dir.join("a.png"), dir.join("png.webp")).unwrap();
    assert!(error(&dir, "png.webp out.png --color-space srgb").contains("is not WebP"));
    assert!(!dir.join("out.png").exists());
}

#[test]
fn same_pixels_as_dwebp() {
    let dir = folder("webp-dwebp");
    for (name, alpha) in [("opaque", false), ("alpha", true)] {
        let source = image::imageops::resize(
            &picture(0, alpha),
            333,
            211,
            image::imageops::FilterType::Triangle,
        );
        source.save(dir.join("source.png")).unwrap();
        for quality in ["-q 60", "-lossless"] {
            let args = format!("-quiet {quality} source.png -o a.webp");
            let tool = |name: &str, args: &str| {
                Command::new(name)
                    .current_dir(&dir)
                    .args(args.split(' '))
                    .status()
            };
            if tool("cwebp", &args).is_err() || tool("dwebp", "-quiet a.webp -o a.png").is_err() {
                eprintln!("skipped: cwebp and dwebp are not installed");
                return;
            }
            run(&dir, "a.webp b.png --force");
            assert!(
                open(dir.join("a.png")) == open(dir.join("b.png")),
                "{name} {quality}"
            );
        }
    }
}
