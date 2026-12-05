//! Decodes encoded pictures with dav1d, an independent decoder, and with `heifer-av1-dec`, and
//! checks that both give the same samples.
//!
//! Opt-in: set `HEIFER_DAV1D` to a dav1d binary.

use std::path::Path;
use std::process::Command;

use heifer_av1_enc::encoder::{ChromaFormat, EncodedImage, EncoderConfig, Planes, encode_image};

fn test_image(w: usize, h: usize, seed: u32) -> Vec<u16> {
    let mut state = seed;
    (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let noise = (state >> 16) % 24;
            let v = 128.0
                + 80.0 * ((x as f64) / 9.0).sin() * ((y as f64) / 13.0).cos()
                + if (x / 16 + y / 16) % 2 == 0 {
                    20.0
                } else {
                    -20.0
                };
            (v as u32 + noise).min(255) as u16
        })
        .collect()
}

fn dav1d(bin: &Path, image: &EncodedImage, dir: &Path) -> Vec<u8> {
    let (input, output) = (dir.join("picture.obu"), dir.join("picture.yuv"));
    // A temporal delimiter, then the picture.
    let mut obus = vec![0x12, 0x00];
    obus.extend_from_slice(&image.data);
    std::fs::write(&input, obus).unwrap();
    let status = Command::new(bin)
        .args(["--demuxer", "section5", "--quiet", "-i"])
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .status()
        .unwrap();
    assert!(status.success(), "dav1d failed");
    std::fs::read(&output).unwrap()
}

#[test]
fn dav1d_decodes_like_heifer() {
    let Some(bin) = std::env::var_os("HEIFER_DAV1D") else {
        eprintln!("HEIFER_DAV1D not set, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("heifer-av1-enc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // 4160 pixels wide: two tile columns.
    let cases = [
        (64usize, 64usize),
        (65, 33),
        (200, 130),
        (1, 1),
        (17, 300),
        (4160, 16),
    ];
    for (i, (w, h)) in cases.into_iter().enumerate() {
        for q in [1u8, 60, 200] {
            // 8-bit 4:2:0, then 10-bit, then monochrome, by turns.
            let (bit_depth, monochrome) = [(8, false), (10, false), (8, true)][i % 3];
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let scale =
                |p: Vec<u16>| -> Vec<u16> { p.into_iter().map(|v| v << (bit_depth - 8)).collect() };
            let y = scale(test_image(w, h, 1));
            let (u, v) = (scale(test_image(cw, ch, 2)), scale(test_image(cw, ch, 3)));
            let planes = Planes {
                y: &y,
                chroma: (!monochrome).then_some((&u[..], &v[..])),
                bit_depth,
            };
            let config = EncoderConfig::default()
                .with_base_q_idx(q)
                .with_chroma_format(if monochrome {
                    ChromaFormat::Monochrome
                } else {
                    ChromaFormat::Yuv420
                });
            let image = encode_image(w as u32, h as u32, planes, &config).unwrap();
            let frames = heifer_av1_dec::frames(&image.data, &image.sequence_header).unwrap();
            let picture = heifer_av1_dec::decode_frame(&frames[0]).unwrap();
            // dav1d writes 8-bit samples as bytes, others as 16-bit little-endian words, and
            // gray planes for monochrome pictures.
            let mut ours: Vec<u8> = Vec::new();
            for &s in picture.planes.iter().flatten() {
                if bit_depth == 8 {
                    ours.push(s as u8);
                } else {
                    ours.extend_from_slice(&s.to_le_bytes());
                }
            }
            let theirs = dav1d(Path::new(&bin), &image, &dir);
            assert_eq!(&theirs[..ours.len()], ours, "{w}x{h} q {q} {bit_depth}-bit");
            let max = f64::from((1u32 << bit_depth) - 1);
            let mse = y
                .iter()
                .zip(&picture.planes[0])
                .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
                .sum::<f64>()
                / y.len() as f64;
            let psnr = 10.0 * (max * max / mse.max(1e-9)).log10();
            assert!(q > 60 || psnr > 38.0, "{w}x{h} q {q}: luma PSNR {psnr:.2}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
