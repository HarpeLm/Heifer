//! Verifies AV1 §7.16 horizontal super-resolution upscaling bit-for-bit against `dav1d` on
//! streams encoded by `aomenc`.
//!
//! Opt-in: set `HEIFER_DAV1D` to a `dav1d` binary (and requires `aomenc` in `PATH` or
//! `/opt/homebrew/bin/aomenc`).

use std::path::{Path, PathBuf};
use std::process::Command;

fn aomenc_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("HEIFER_AOMENC") {
        return Some(PathBuf::from(p));
    }
    let brew = Path::new("/opt/homebrew/bin/aomenc");
    if brew.exists() {
        return Some(brew.to_path_buf());
    }
    None
}

fn make_y4m(w: usize, h: usize, frames: usize, bit_depth: u8, yuv444: bool) -> Vec<u8> {
    let csp = match (yuv444, bit_depth) {
        (true, 8) => "C444",
        (false, 8) => "C420jpeg",
        (true, 10) => "C444p10",
        (false, 10) => "C420p10",
        _ => unreachable!(),
    };
    let mut out = format!("YUV4MPEG2 W{w} H{h} F10:1 Ip A0:0 {csp}\n").into_bytes();
    let (cw, ch) = if yuv444 {
        (w, h)
    } else {
        (w.div_ceil(2), h.div_ceil(2))
    };
    let shift = bit_depth - 8;
    for t in 0..frames {
        out.extend_from_slice(b"FRAME\n");
        for y in 0..h {
            for x in 0..w {
                let block = if x.abs_diff(24 + t * 8) < 10 && y.abs_diff(20 + t * 4) < 10 {
                    215u16
                } else {
                    (40 + ((x * 5 + y * 3 + t * 11) % 170)) as u16
                };
                let v = block << shift;
                if bit_depth == 8 {
                    out.push(v as u8);
                } else {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        for plane in 0..2usize {
            for y in 0..ch {
                for x in 0..cw {
                    let base = if plane == 0 { 95 } else { 155 };
                    let v = (((base + ((x * 3 + y * 2 + t * 5) % 45)) as u16) & 255) << shift;
                    if bit_depth == 8 {
                        out.push(v as u8);
                    } else {
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                }
            }
        }
    }
    out
}

fn decode_with_dav1d(dav1d: &Path, obus: &Path, out: &Path) -> Vec<u8> {
    let status = Command::new(dav1d)
        .args(["--demuxer", "section5", "--quiet", "-i"])
        .arg(obus)
        .arg("-o")
        .arg(out)
        .status()
        .unwrap();
    assert!(status.success(), "dav1d failed on {}", obus.display());
    std::fs::read(out).unwrap()
}

#[test]
fn superres_matches_dav1d_bit_exact() {
    let Some(dav1d) = std::env::var_os("HEIFER_DAV1D").map(PathBuf::from) else {
        eprintln!("HEIFER_DAV1D not set, skipping");
        return;
    };
    let Some(aomenc) = aomenc_bin() else {
        eprintln!("aomenc not found, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("heifer-superres-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut failures = Vec::new();

    // (name, w, h, frames, bit_depth, yuv444, denom, cdef, lr)
    let cases = [
        (
            "8b_420_denom12_all_filters",
            256usize,
            160usize,
            1usize,
            8u8,
            false,
            12u8,
            1u8,
            1u8,
        ),
        ("8b_420_odd201_denom11", 201, 101, 1, 8, false, 11, 1, 1),
        ("8b_420_denom9_no_cdef_lr", 192, 128, 1, 8, false, 9, 0, 1),
        ("8b_420_denom16_nofilt", 256, 128, 1, 8, false, 16, 0, 0),
        ("8b_420_narrow_denom16", 24, 64, 1, 8, false, 16, 1, 1),
        ("8b_444_denom12", 160, 112, 1, 8, true, 12, 1, 1),
        ("10b_420_denom12", 192, 128, 1, 10, false, 12, 1, 1),
        ("inter_4frames_denom12", 192, 128, 4, 8, false, 12, 1, 1),
    ];

    for (name, w, h, nframes, bit_depth, yuv444, denom, cdef, lr) in cases {
        let y4m_path = dir.join(format!("{name}.y4m"));
        let obu_path = dir.join(format!("{name}.obu"));
        let yuv_path = dir.join(format!("{name}.yuv"));
        std::fs::write(&y4m_path, make_y4m(w, h, nframes, bit_depth, yuv444)).unwrap();

        let mut cmd = Command::new(&aomenc);
        cmd.arg("--obu")
            .arg("--quiet")
            .arg(if nframes == 1 {
                "--usage=2"
            } else {
                "--usage=0"
            })
            .arg("--cpu-used=6")
            .arg("--cq-level=36")
            .arg(format!("--profile={}", usize::from(yuv444)))
            .arg(format!("--bit-depth={bit_depth}"))
            .arg(format!("--input-bit-depth={bit_depth}"))
            .arg("--superres-mode=1")
            .arg(format!("--superres-denominator={denom}"))
            .arg(format!("--superres-kf-denominator={denom}"))
            .arg(format!("--enable-cdef={cdef}"))
            .arg(format!("--enable-restoration={lr}"))
            .arg("-o")
            .arg(&obu_path)
            .arg(&y4m_path);
        let status = cmd.status().unwrap();
        assert!(status.success(), "aomenc failed on {name}");

        let obus = std::fs::read(&obu_path).unwrap();
        let coded_frames = heifer_av1_dec::frames(&obus, &[]).unwrap();
        assert!(
            coded_frames
                .iter()
                .any(|f| f.header.upscaled_width != f.header.frame_width),
            "{name}: aomenc did not enable superres"
        );
        let expected = decode_with_dav1d(&dav1d, &obu_path, &yuv_path);

        for threads in [1usize, 8usize] {
            let mut decoder = heifer_av1_dec::Decoder::new().with_threads(threads);
            let mut ours: Vec<u8> = Vec::new();
            let mut shown = 0usize;
            for frame in &coded_frames {
                if let Some(pic) = decoder.decode(frame).unwrap() {
                    assert_eq!((pic.width, pic.height), (w as u32, h as u32), "{name}");
                    for &s in pic.planes.iter().flatten() {
                        if bit_depth == 8 {
                            ours.push(s as u8);
                        } else {
                            ours.extend_from_slice(&s.to_le_bytes());
                        }
                    }
                    shown += 1;
                }
            }
            assert_eq!(shown, nframes, "{name} ({threads}T)");
            assert_eq!(ours.len(), expected.len(), "{name} byte len ({threads}T)");
            if ours != expected {
                let mismatch = ours
                    .iter()
                    .zip(&expected)
                    .position(|(a, b)| a != b)
                    .unwrap();
                eprintln!(
                    "MISMATCH {name} ({threads}T) at byte {mismatch}/{}: ours={}, dav1d={}",
                    ours.len(),
                    ours[mismatch],
                    expected[mismatch]
                );
                failures.push(name.to_string());
                break;
            }
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(failures.is_empty(), "failed cases: {failures:?}");
}
