//! Decodes the pictures of `scripts/fetch-corpus.sh` and compares them with `tests/corpus/decoded.tsv`:
//! the results are the same on every system. `HEIFER_WRITE_CORPUS=1` writes that file again.
#![cfg(all(feature = "heic", feature = "avif", feature = "metadata"))]

use std::fmt::Write;
use std::io::Cursor;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use heifer::{DecodeControl, Error, Image, Options, PreviewOptions, ReadError, Region, Sample};

/// HDR pictures: their sRGB version goes through the `powf` of the system, only its size is recorded.
const HDR: [&str; 3] = [
    "6bc6db3914-93FG5564.HIF",
    "ac337f17a8-93FG5559.HIF",
    "e6c2a3a259-TestHDR.heic",
];

/// The size, the alpha and a hash of the samples (FNV-1a).
fn summary<S: Sample>(image: Result<Image<S>, Error>) -> String {
    let Ok(image) = image else {
        return "error".into();
    };
    let hash = image.data.iter().fold(0xcbf2_9ce4_8422_2325, |h, v| {
        (h ^ u64::from(v.to_u16())).wrapping_mul(0x0100_0000_01b3)
    });
    let alpha = if image.has_alpha { "a" } else { "" };
    let Image { width, height, .. } = image;
    format!("{width}x{height}{alpha}:{hash:016x}")
}

/// Every way of decoding a file, and the disagreements between those that must give the same.
fn decode(name: &str, bytes: &[u8], problems: &mut Vec<&str>) -> String {
    let options = Options::new()
        .with_max_threads(1)
        .with_max_pixels(60_000_000);
    let whole = heifer::decode_with_options(bytes, &options).ok();
    let mut check = |what, same: bool| {
        if !same {
            problems.push(what);
        }
    };
    let threads = heifer::decode_with_options(bytes, &options.with_max_threads(4));
    check("4 threads differ", threads.ok() == whole);
    let reader = heifer::decode_reader_with_options(Cursor::new(bytes), &options);
    check("the reader differs", reader.ok() == whole);
    let control = DecodeControl::new();
    let controlled = heifer::decode_with_control(bytes, &options, &control);
    check("a control changes the image", controlled.ok() == whole);

    let info = heifer::read_info(bytes).ok();
    check(
        "read_info differs from reader",
        heifer::read_info_reader(Cursor::new(bytes)).ok() == info,
    );
    check(
        "read_metadata differs from reader",
        heifer::read_metadata(bytes).ok() == heifer::read_metadata_reader(Cursor::new(bytes)).ok(),
    );
    check(
        "read_sequence differs from reader",
        heifer::read_sequence(bytes).ok() == heifer::read_sequence_reader(Cursor::new(bytes)).ok(),
    );

    if let Some(ref img) = whole {
        check(
            "read_info disagrees with decode",
            info.is_some_and(|i| {
                (i.width, i.height, i.bit_depth, i.has_alpha)
                    == (img.width, img.height, img.bit_depth, img.has_alpha)
            }),
        );
        if u64::from(img.width) * u64::from(img.height) <= 1_500_000 {
            let regions = [
                Region::new(0, 0, 17, 13),
                Region::new(img.width / 2, img.height / 2, 17, 13),
                Region::new(
                    img.width.saturating_sub(17),
                    img.height.saturating_sub(13),
                    17,
                    13,
                ),
            ];
            for r in regions {
                let expected = img.crop(r.x, r.y, r.width, r.height);
                check(
                    "region differs from crop",
                    heifer::decode_region_with_options(bytes, r, &options).ok()
                        == Some(expected.clone()),
                );
                check(
                    "reader region differs from crop",
                    heifer::decode_reader_region_with_options(Cursor::new(bytes), r, &options).ok()
                        == Some(expected),
                );
            }
        }
    }

    let preview = PreviewOptions::new(100, 100)
        .with_decode_options(options)
        .with_to_srgb(false);
    let whole = whole.ok_or(Error::Cancelled);
    let mut srgb = summary(heifer::decode_srgb_rgba8(bytes, &options));
    if let (true, Some(size)) = (HDR.contains(&name), srgb.find(':')) {
        srgb.truncate(size);
    }
    format!(
        "{}\t{srgb}\t{}",
        summary(whole),
        summary(heifer::decode_preview_rgba8(bytes, &preview)),
    )
}

#[test]
fn the_corpus_decodes_as_recorded() {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus");
    let Ok(files) = std::fs::read_dir(corpus.join("files")) else {
        assert!(
            std::env::var_os("HEIFER_REQUIRE_CORPUS").is_none(),
            "run scripts/fetch-corpus.sh"
        );
        return;
    };
    let mut files: Vec<_> = files.map(|f| f.unwrap().path()).collect();
    files.sort();
    let (next, lines) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    let work = || {
        while let Some(file) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            let mut problems = Vec::new();
            let name = file.file_name().unwrap().to_str().unwrap();
            let decoded = decode(name, &std::fs::read(file).unwrap(), &mut problems);
            let line = format!("{name}\t{decoded}");
            lines.lock().unwrap().push((line, problems));
        }
    };
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(work);
        }
    });
    let mut lines = lines.into_inner().unwrap();
    lines.sort();

    let recorded = corpus.join("decoded.tsv");
    let mut report = String::new();
    for (line, problems) in lines.iter().filter(|(_, problems)| !problems.is_empty()) {
        writeln!(report, "{line}: {problems:?}").unwrap();
    }
    let lines: Vec<_> = lines.into_iter().map(|(line, _)| line).collect();
    if std::env::var_os("HEIFER_WRITE_CORPUS").is_some() {
        std::fs::write(&recorded, lines.join("\n") + "\n").unwrap();
    }
    let recorded = std::fs::read_to_string(recorded).unwrap();
    let recorded: Vec<_> = recorded.lines().collect();
    for line in lines.iter().filter(|l| !recorded.contains(&l.as_str())) {
        writeln!(report, "now {line}").unwrap();
    }
    for line in recorded.iter().filter(|r| !lines.iter().any(|l| l == *r)) {
        writeln!(report, "was {line}").unwrap();
    }
    assert!(report.is_empty(), "{report}");
    println!("{} files", lines.len());
}

#[test]
fn corpus_error_categories_and_feature_expectations() {
    let files_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus/files");
    if !files_dir.is_dir() {
        assert!(
            std::env::var_os("HEIFER_REQUIRE_CORPUS").is_none(),
            "run scripts/fetch-corpus.sh"
        );
        return;
    }
    let read = |name: &str| std::fs::read(files_dir.join(name)).unwrap();
    let options = Options::new().with_max_threads(1);

    // 1. All 6 empty clean-aperture files fail with Invalid across info, decode, reader, preview.
    for name in [
        "d-clapx-outside.heic",
        "d-clapx-tiny.heic",
        "d-clapx-zero.heic",
        "d-clapx-g-outside.heic",
        "d-clapx-g-tiny.heic",
        "d-clapx-g-zero.heic",
    ] {
        let bytes = read(name);
        assert!(
            matches!(heifer::read_info(&bytes), Err(Error::Invalid(_))),
            "{name}"
        );
        assert!(
            matches!(heifer::decode(&bytes), Err(Error::Invalid(_))),
            "{name}"
        );
        assert!(
            matches!(
                heifer::decode_reader(Cursor::new(&bytes)),
                Err(ReadError::Heif(Error::Invalid(_)))
            ),
            "{name}"
        );
        assert!(
            matches!(
                heifer::decode_preview_rgba8(&bytes, &PreviewOptions::new(64, 64)),
                Err(Error::Invalid(_))
            ),
            "{name}"
        );
    }

    // 2. Unsupported JPEG-in-HEIF main image.
    let jpeg = read("3faa016281-jpeg.heif");
    assert!(matches!(heifer::decode(&jpeg), Err(Error::Unsupported(_))));

    // 3. Sequence-only file: explicit Unsupported diagnostic on still APIs, sequence API succeeds.
    let anim = read("55914f80b5-anim.heic");
    let anim_info = heifer::read_info(&anim).unwrap();
    assert!(!anim_info.has_primary_image && anim_info.has_sequence);
    assert!(
        heifer::decode_sequence(&anim)
            .unwrap()
            .next()
            .unwrap()
            .is_ok()
    );
    assert!(matches!(
        heifer::decode(&anim),
        Err(Error::Unsupported(msg)) if msg.contains("decode_sequence")
    ));
    assert!(matches!(
        heifer::decode_reader(Cursor::new(&anim)),
        Err(ReadError::Heif(Error::Unsupported(msg))) if msg.contains("decode_sequence")
    ));

    // 4. Limited-range alpha planes expand consistently across single, grid, colr, and 4:2:0.
    for name in [
        "a-limited-vui.heic",
        "a-grid-limited-vui.heic",
        "a-limited-colr.heic",
        "a-yuv420-alpha-limited.heic",
    ] {
        let bytes = read(name);
        let img = heifer::decode_rgba8(&bytes, &options).unwrap();
        let alphas: Vec<u8> = img.data.chunks_exact(4).map(|p| p[3]).collect();
        let min = *alphas.iter().min().unwrap();
        let max = *alphas.iter().max().unwrap();
        assert_eq!((min, max), (48, 234), "{name}");
    }
    let c006 = heifer::decode_rgba8(&read("97a8b81b5f-C006.heic"), &options).unwrap();
    let c006_alpha: Vec<u8> = c006.data.chunks_exact(4).map(|p| p[3]).collect();
    assert_eq!(
        (
            *c006_alpha.iter().min().unwrap(),
            *c006_alpha.iter().max().unwrap()
        ),
        (0, 255)
    );

    // 5. Sony HIF decodes its smallest HEVC thumbnail (skipping the tiny JPEG thumbnail).
    let sony = read("8557057519-Sony.HIF");
    let thumb = heifer::decode_thumbnail_with_options(&sony, &options)
        .unwrap()
        .expect("Sony HEVC thumbnail");
    let thumb_rdr = heifer::decode_thumbnail_reader_with_options(Cursor::new(&sony), &options)
        .unwrap()
        .expect("Sony HEVC thumbnail reader");
    assert_eq!((thumb.width, thumb.height), (320, 212));
    assert_eq!(thumb, thumb_rdr);

    // 6. Nested grid `g-gridofgrid.heic` passes all 4 corners on reader region APIs.
    let gog = read("g-gridofgrid.heic");
    let gog_full = heifer::decode_with_options(&gog, &options).unwrap();
    let gog_srgb = heifer::decode_srgb_with_options(&gog, &options).unwrap();
    let gog_hdr = heifer::decode_hdr_with_options(&gog, &options, 4.0).unwrap();
    for r in [
        Region::new(0, 0, 17, 13),
        Region::new(239, 0, 17, 13),
        Region::new(0, 115, 17, 13),
        Region::new(239, 115, 17, 13),
    ] {
        assert_eq!(
            heifer::decode_reader_region_with_options(Cursor::new(&gog), r, &options).unwrap(),
            gog_full.crop(r.x, r.y, r.width, r.height)
        );
        assert_eq!(
            heifer::decode_reader_region_srgb_with_options(Cursor::new(&gog), r, &options).unwrap(),
            gog_srgb.crop(r.x, r.y, r.width, r.height)
        );
        let hdr_r =
            heifer::decode_hdr_reader_region_with_options(Cursor::new(&gog), r, &options, 4.0)
                .unwrap();
        let mut expected_hdr = Vec::with_capacity((r.width * r.height * 3) as usize);
        for y in r.y..r.y + r.height {
            let row = (y as usize * gog_hdr.width as usize + r.x as usize) * 3;
            expected_hdr.extend_from_slice(&gog_hdr.data[row..row + r.width as usize * 3]);
        }
        assert_eq!(hdr_r.data, expected_hdr);
    }

    // 7. Partial-tile alpha grid preserves `has_alpha` on opaque regions.
    let pta = read("a-tile-alpha-first-only.heic");
    let pta_full = heifer::decode_rgba8(&pta, &options).unwrap();
    assert!(pta_full.has_alpha);
    for r in [Region::new(96, 64, 17, 13), Region::new(175, 115, 17, 13)] {
        let expected = pta_full.crop(r.x, r.y, r.width, r.height);
        assert!(expected.has_alpha);
        assert_eq!(
            heifer::decode_region_rgba8(&pta, r, &options).unwrap(),
            expected
        );
        assert_eq!(
            heifer::decode_reader_region_rgba8(Cursor::new(&pta), r, &options).unwrap(),
            expected
        );
    }
}
