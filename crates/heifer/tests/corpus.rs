//! Decodes the pictures of `scripts/fetch-corpus.sh` and compares them with `tests/corpus/decoded.tsv`:
//! the results are the same on every system. `HEIFER_WRITE_CORPUS=1` writes that file again.
#![cfg(all(feature = "heic", feature = "avif"))]

use std::fmt::Write;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use heifer::{DecodeControl, Error, Image, Options, PreviewOptions, Sample};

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
    let reader = heifer::decode_reader_with_options(std::io::Cursor::new(bytes), &options);
    check("the reader differs", reader.ok() == whole);
    let control = DecodeControl::new();
    let controlled = heifer::decode_with_control(bytes, &options, &control);
    check("a control changes the image", controlled.ok() == whole);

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
