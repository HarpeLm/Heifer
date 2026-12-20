//! `--color-space display-p3` output must carry a Display P3 ICC profile, or viewers show the
//! Display P3 pixel values as sRGB.

use std::path::PathBuf;
use std::process::Command;

use image::{ImageDecoder, ImageReader};

#[test]
fn display_p3_output_embeds_display_p3_icc_profile() {
    let dir = std::env::temp_dir().join(format!("heifer-p3-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let src = heifer::Image::filled(128, 128, 8, [160, 120, 80, 255]);
    let bytes = heifer::encode_with_metadata(
        &src,
        &heifer::Metadata::new(),
        &heifer::EncodeOptions::default(),
    )
    .unwrap();
    let input: PathBuf = dir.join("in.heic");
    std::fs::write(&input, &bytes).unwrap();
    let output = dir.join("p3.png");

    let status = Command::new(env!("CARGO_BIN_EXE_heifer"))
        .arg(&input)
        .arg(&output)
        .args(["--color-space", "display-p3"])
        .status()
        .unwrap();
    assert!(status.success());

    let icc = ImageReader::open(&output)
        .unwrap()
        .with_guessed_format()
        .unwrap()
        .into_decoder()
        .unwrap()
        .icc_profile()
        .unwrap()
        .expect("display-p3 output has no ICC profile");
    std::fs::remove_dir_all(&dir).unwrap();

    // Colorant `rXYZ`/`gXYZ`/`bXYZ` values (D50) are the Display P3 primaries, not sRGB's.
    for (sig, want) in [
        (b"rXYZ", [0.515_121, 0.241_190, -0.001_054]),
        (b"gXYZ", [0.291_993, 0.692_245, 0.041_888]),
        (b"bXYZ", [0.157_199, 0.066_566, 0.784_128]),
    ] {
        let count = u32::from_be_bytes(icc[128..132].try_into().unwrap()) as usize;
        let entry = (0..count)
            .map(|i| 132 + 12 * i)
            .find(|&e| &icc[e..e + 4] == sig)
            .expect("profile has no colorant tag");
        let off = u32::from_be_bytes(icc[entry + 4..entry + 8].try_into().unwrap()) as usize;
        for (k, w) in want.iter().enumerate() {
            let at = off + 8 + 4 * k;
            let raw = i32::from_be_bytes(icc[at..at + 4].try_into().unwrap());
            let got = raw as f64 / 65536.0;
            assert!(
                (got - w).abs() < 1e-3,
                "colorant {k} is {got}, expected {w}"
            );
        }
    }
}
