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

/// The bytes of a chunk of a WebP file.
fn first_chunk(bytes: &[u8], id: &[u8; 4]) -> Option<Vec<u8>> {
    let mut rest = &bytes[12..];
    while rest.len() >= 8 {
        let size = u32::from_le_bytes(rest[4..8].try_into().unwrap()) as usize;
        if rest[..4] == *id {
            return Some(rest[8..8 + size].to_vec());
        }
        rest = &rest[8 + size.next_multiple_of(2)..];
    }
    None
}

#[test]
fn stills_are_written_lossless_or_at_a_quality() {
    let dir = folder("webp-output");
    let (opaque, alpha) = (picture(0, false), picture(3, true));
    opaque.save(dir.join("opaque.png")).unwrap();
    alpha.save(dir.join("alpha.png")).unwrap();
    let written = |args: &str| {
        run(&dir, &format!("{args} --force"));
        std::fs::read(dir.join("out.webp")).unwrap()
    };
    for (name, image) in [("opaque", &opaque), ("alpha", &alpha)] {
        for args in [
            "",
            " --lossless",
            " --lossless -q 5",
            " --speed slow",
            " --format lossless",
        ] {
            let webp = written(&format!("{name}.png out.webp{args}"));
            assert_eq!(
                heifer::read_info(&webp).unwrap().item_type.0,
                *b"VP8L",
                "{args}"
            );
            assert!(open(dir.join("out.webp")) == *image, "{name}{args}");
        }
        let sizes = ["-q 5", "-q 95", "-q 95 --speed fast", "--format 420"].map(|args| {
            let webp = written(&format!("{name}.png out.webp {args}"));
            assert_eq!(
                heifer::read_info(&webp).unwrap().item_type.0,
                *b"VP8 ",
                "{args}"
            );
            webp.len()
        });
        assert!(sizes[0] < sizes[1] && sizes[1] != sizes[2], "{sizes:?}");
    }
    let plain = written("opaque.png out.webp -q 90");
    assert!(plain != written("opaque.png out.webp -q 90 --sharp-yuv"));
    let mut noisy = opaque.clone();
    for (i, px) in noisy.pixels_mut().enumerate() {
        px.0[i % 3] ^= (i * i / 7 % 8) as u8;
    }
    noisy.save(dir.join("noisy.png")).unwrap();
    let exact = written("noisy.png out.webp");
    let near = written("noisy.png out.webp --near-lossless 40");
    assert!(
        near.len() * 10 < exact.len() * 9,
        "{} {}",
        near.len(),
        exact.len()
    );
    // 16-bit inputs are reduced.
    let deep = DynamicImage::ImageRgba8(alpha.clone()).into_rgba16();
    deep.save(dir.join("deep.png")).unwrap();
    written("deep.png out.webp");
    assert!(open(dir.join("out.webp")) == alpha);

    // The profile and the EXIF data are kept, without the orientation.
    std::fs::write(dir.join("rotated.webp"), webp(&opaque, 6)).unwrap();
    run(&dir, "rotated.webp p3.png --color-space display-p3");
    let p3 = heifer::read_metadata(&written("p3.png out.webp")).unwrap();
    assert!(p3.icc_profile.is_some());
    let exif = heifer::read_metadata(&written("rotated.webp out.webp -q 90")).unwrap();
    assert!(
        exif.exif_fields()
            .unwrap()
            .orientation()
            .is_none_or(|o| o == 1)
    );
    let stripped = written("rotated.webp out.webp --strip-exif");
    assert_eq!(heifer::read_metadata(&stripped).unwrap().exif, None);

    for (args, message) in [
        ("--format 444", "4:4:4"),
        ("--max-size 10K", "--max-size only applies"),
        ("--fps 10", "--frames"),
        ("--sharp-yuv", "with -q"),
        ("--near-lossless 101", "0 to 100"),
        ("--near-lossless 60 -q 90", "only applies to lossless WebP"),
        ("--sharp-yuv --lossless -q 90", "with -q"),
    ] {
        let error = error(&dir, &format!("opaque.png new.webp {args}"));
        assert!(error.contains(message), "{error}");
    }
    for output in ["new.png", "new.heic", "new.heics", "new.png --frames"] {
        for (option, message) in [
            ("--sharp-yuv -q 90", "--sharp-yuv only applies"),
            ("--near-lossless 60", "--near-lossless only applies"),
        ] {
            let error = error(&dir, &format!("opaque.png {output} {option}"));
            assert!(error.contains(message), "{error}");
        }
    }
    let animated = error(&dir, "opaque.png new.webp --frames --near-lossless 60");
    assert!(animated.contains("does not apply to animations"));
    assert!(!dir.join("new.webp").exists() && !dir.join("new.partial").exists());
}

/// The loop count, the durations in milliseconds and the frames of an animated file.
fn played(path: PathBuf) -> (u16, Vec<u32>, Vec<RgbaImage>) {
    let bytes = std::fs::read(path).unwrap();
    let info = heifer::read_sequence(&bytes).unwrap().unwrap();
    let durations = info
        .frames
        .iter()
        .map(|f| (f.duration * 1000.0).round() as u32);
    let frames = heifer::decode_sequence(&bytes).unwrap().map(|frame| {
        let frame = frame.unwrap();
        RgbaImage::from_raw(frame.width, frame.height, frame.to_rgba8()).unwrap()
    });
    (info.loop_count, durations.collect(), frames.collect())
}

#[test]
fn animations_are_written_with_their_timing() {
    let dir = folder("webp-animated-output");
    let frames = [0, 20, 7].map(|seed| picture(seed, false));

    // An animated WebP that plays twice, rotated.
    let mut file = animation(&frames, true);
    let anim = file.windows(4).position(|w| w == b"ANIM").unwrap();
    file[anim + 12] = 2;
    std::fs::write(dir.join("in.webp"), file).unwrap();
    run(&dir, "in.webp out.webp --frames");
    let upright = frames.each_ref().map(image::imageops::rotate90).to_vec();
    assert!(played(dir.join("out.webp")) == (2, vec![80; 3], upright.clone()));
    let bytes = std::fs::read(dir.join("out.webp")).unwrap();
    let exif = heifer::read_metadata(&bytes).unwrap();
    assert!(
        exif.exif_fields()
            .unwrap()
            .orientation()
            .is_none_or(|o| o == 1)
    );
    // Without --frames, the first one.
    run(&dir, "in.webp still.webp");
    let still = std::fs::read(dir.join("still.webp")).unwrap();
    assert_eq!(heifer::read_sequence(&still).unwrap(), None);
    assert!(open(dir.join("still.webp")) == upright[0]);

    // HEIF sequences, and lossy output at another rate.
    run(&dir, "in.webp in.heics --lossless");
    run(&dir, "in.heics heics.webp --frames");
    assert!(played(dir.join("heics.webp")) == (1, vec![80; 3], upright.clone()));
    run(&dir, "in.heics lossy.webp --frames -q 80 --fps 20");
    let (_, durations, lossy) = played(dir.join("lossy.webp"));
    assert!(durations == [50; 3] && lossy != upright);

    // APNG, which plays for ever here.
    run(&dir, "in.webp in.apng --frames");
    std::fs::rename(dir.join("in.apng"), dir.join("in.png")).unwrap();
    run(&dir, "in.png apng.webp --frames");
    assert!(played(dir.join("apng.webp")) == (0, vec![80; 3], upright));
    assert!(error(&dir, "still.webp x.webp --frames").contains("not an animation"));
    assert!(error(&dir, "in.webp x.webp --frames -s 10K").contains("--max-size only applies"));

    // Several pictures.
    for (i, frame) in frames.iter().enumerate() {
        frame.save(dir.join(format!("f{i}.png"))).unwrap();
    }
    run(&dir, "f0.png f1.png f2.png pictures.webp --fps 10");
    assert!(played(dir.join("pictures.webp")) == (0, vec![100; 3], frames.to_vec()));
    let before = std::fs::read(dir.join("still.webp")).unwrap();
    assert!(error(&dir, "f0.png f1.png still.webp").contains("--force"));
    assert!(std::fs::read(dir.join("still.webp")).unwrap() == before);

    // A file has one profile: all the pictures must have it.
    for name in ["f0", "f1"] {
        run(&dir, &format!("{name}.png {name}.webp"));
        run(
            &dir,
            &format!("{name}.webp {name}-p3.png --color-space display-p3"),
        );
    }
    run(&dir, "f0-p3.png f1-p3.png p3.webp");
    let p3 = std::fs::read(dir.join("p3.webp")).unwrap();
    assert!(first_chunk(&p3, b"ICCP").is_some());
    assert!(error(&dir, "f0-p3.png f1.png mixed.webp").contains("colour profile"));
    run(&dir, "p3.webp again.webp --frames");
    let again = std::fs::read(dir.join("again.webp")).unwrap();
    assert_eq!(first_chunk(&again, b"ICCP"), first_chunk(&p3, b"ICCP"));
}

/// GIFs without a loop extension play once, and the others once more than it says: as browsers and
/// `gif2webp` do.
#[test]
fn gif_loops_and_pixels_match_gif2webp() {
    use image::codecs::gif::{GifEncoder, Repeat};
    let dir = folder("webp-gif");
    for (name, repeat, plays) in [
        ("once", None, 1),
        ("ever", Some(Repeat::Infinite), 0),
        ("three", Some(Repeat::Finite(3)), 4),
    ] {
        let mut gif = Vec::new();
        let mut encoder = GifEncoder::new(&mut gif);
        if let Some(repeat) = repeat {
            encoder.set_repeat(repeat).unwrap();
        }
        for seed in [0, 20, 7] {
            let delay = image::Delay::from_numer_denom_ms(120, 1);
            let frame = image::Frame::from_parts(picture(seed, false), 0, 0, delay);
            encoder.encode_frame(frame).unwrap();
        }
        drop(encoder);
        // A profile, before the first extension.
        let at = gif
            .windows(2)
            .position(|w| w == b"\x21\xFF" || w == b"\x21\xF9")
            .unwrap();
        gif.splice(at..at, *b"\x21\xFF\x0BICCRGBG1012\x09a profile\0");
        std::fs::write(dir.join(format!("{name}.gif")), gif).unwrap();
        run(&dir, &format!("{name}.gif {name}.webp --frames"));
        let webp = std::fs::read(dir.join(format!("{name}.webp"))).unwrap();
        assert_eq!(first_chunk(&webp, b"ICCP").unwrap(), b"a profile");
        let ours = played(dir.join(format!("{name}.webp")));
        assert_eq!((ours.0, &ours.1[..]), (plays, &[120; 3][..]), "{name}");
        let args = format!("-quiet {name}.gif -o {name}-libwebp.webp");
        let mut tool = Command::new("gif2webp");
        if tool
            .current_dir(&dir)
            .args(args.split(' '))
            .status()
            .is_err()
        {
            eprintln!("skipped: gif2webp is not installed");
            continue;
        }
        assert!(
            ours == played(dir.join(format!("{name}-libwebp.webp"))),
            "{name}"
        );
    }
}

#[test]
fn long_delays_reach_animated_png() {
    let dir = folder("webp-long-delays");
    for i in 0..2 {
        picture(i * 9, false)
            .save(dir.join(format!("f{i}.png")))
            .unwrap();
    }
    run(&dir, "f0.png f1.png slow.webp --fps 0.01");
    run(&dir, "slow.webp slow.apng --frames");
    let file = std::io::BufReader::new(std::fs::File::open(dir.join("slow.apng")).unwrap());
    let mut reader = png::Decoder::new(file).read_info().unwrap();
    let mut buffer = vec![0; reader.output_buffer_size().unwrap()];
    for _ in 0..2 {
        reader.next_frame(&mut buffer).unwrap();
        let control = reader.info().frame_control().unwrap();
        assert_eq!((control.delay_num, control.delay_den), (100, 1));
    }
}
