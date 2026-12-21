//! Verifies AV1 error-resilient streams (`--error-resilient=1`) encoded by `aomenc`:
//! - full streams decode identically to `dav1d` when `HEIFER_DAV1D` is set;
//! - dropping a temporal unit causes reference slot invalidation and returns an error cleanly
//!   instead of decoding from a stale slot or panicking.
//!
//! Requires `aomenc` in `HEIFER_AOMENC` or `/opt/homebrew/bin/aomenc`; skips gracefully otherwise.

use heifer_av1_dec::{Decoder, FrameParser, ObuType};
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

fn make_y4m(w: usize, h: usize, frames: usize) -> Vec<u8> {
    let mut out = format!("YUV4MPEG2 W{w} H{h} F10:1 Ip A0:0 C420jpeg\n").into_bytes();
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    for t in 0..frames {
        out.extend_from_slice(b"FRAME\n");
        for y in 0..h {
            for x in 0..w {
                let block = if x.abs_diff(16 + t * 10) < 10 && y.abs_diff(20 + t * 6) < 10 {
                    215u8
                } else {
                    (40 + ((x * 5 + y * 3 + t * 13) % 170)) as u8
                };
                out.push(block);
            }
        }
        for plane in 0..2usize {
            for y in 0..ch {
                for x in 0..cw {
                    let base = if plane == 0 { 95 } else { 155 };
                    out.push((base + ((x * 3 + y * 2 + t * 7) % 45)) as u8);
                }
            }
        }
    }
    out
}

/// Splits an Annex-B-less AV1 OBU bitstream (with `has_size_field = 1`) into temporal units
/// delimited by `TemporalDelimiter` OBUs.
fn split_temporal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut units = Vec::new();
    let mut pos = 0;
    let mut start = None;
    while pos < data.len() {
        let obu_start = pos;
        let header = data[pos];
        pos += 1;
        let obu_type = (header >> 3) & 0x0F;
        let ext = (header >> 2) & 1 != 0;
        let has_size = (header >> 1) & 1 != 0;
        if ext {
            pos += 1;
        }
        assert!(has_size, "expected OBU stream with size fields");
        let mut size = 0usize;
        for i in 0..8 {
            let b = data[pos];
            pos += 1;
            size |= usize::from(b & 0x7F) << (i * 7);
            if b & 0x80 == 0 {
                break;
            }
        }
        if obu_type == 2 {
            // TemporalDelimiter starts a new temporal unit.
            if let Some(s) = start {
                units.push(&data[s..obu_start]);
            }
            start = Some(obu_start);
        }
        pos += size;
    }
    if let Some(s) = start
        && s < data.len()
    {
        units.push(&data[s..]);
    }
    units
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
fn error_resilient_stream_and_dropped_frame() {
    let Some(aomenc) = aomenc_bin() else {
        eprintln!("aomenc not found, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("heifer-er-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let y4m_path = dir.join("in.y4m");
    let obu_path = dir.join("out.obu");
    let ref_path = dir.join("ref.yuv");

    std::fs::write(&y4m_path, make_y4m(64, 64, 4)).unwrap();
    let status = Command::new(&aomenc)
        .args([
            "--obu",
            "--error-resilient=1",
            "--lag-in-frames=0",
            "--passes=1",
            "--cpu-used=8",
            "--end-usage=q",
            "--cq-level=30",
            "--quiet",
            "-o",
        ])
        .arg(&obu_path)
        .arg(&y4m_path)
        .status()
        .unwrap();
    assert!(status.success(), "aomenc failed");

    let obu = std::fs::read(&obu_path).unwrap();
    let units = split_temporal_units(&obu);
    assert!(units.len() >= 4, "expected >= 4 TUs, got {}", units.len());

    // Ensure the stream uses error-resilient inter frames.
    let frames = heifer_av1_dec::frames(&obu, &[]).unwrap();
    assert!(frames.len() >= 4);
    assert!(
        frames
            .iter()
            .any(|f| !f.header.is_intra() && f.header.error_resilient_mode),
        "expected at least one error-resilient inter frame"
    );

    // Full stream decodes cleanly (and matches dav1d bit-for-bit when available).
    let mut decoder = Decoder::new();
    let mut got = Vec::new();
    for frame in &frames {
        if let Some(pic) = decoder.decode(frame).unwrap() {
            for plane in &pic.planes {
                for &s in plane {
                    got.push(s as u8);
                }
            }
        }
    }
    if let Some(dav1d) = std::env::var_os("HEIFER_DAV1D").map(PathBuf::from) {
        let expected = decode_with_dav1d(&dav1d, &obu_path, &ref_path);
        assert_eq!(got, expected, "error-resilient decode differs from dav1d");
    }

    // Also verify FrameParser parses every TU sequentially.
    let mut parser = FrameParser::default();
    let mut has_seq = false;
    for unit in &units {
        if heifer_av1_dec::obus(unit)
            .filter_map(Result::ok)
            .any(|o| o.obu_type == ObuType::SequenceHeader)
        {
            has_seq = true;
        }
        let parsed = parser.parse(unit).unwrap();
        assert!(!parsed.is_empty());
    }
    assert!(has_seq);

    // Dropping TU 1 (simulating packet loss) must cause a clean error on a later TU
    // whose `ref_order_hint` disagrees with the stale slot left behind by TU 0.
    let mut lossy = Vec::new();
    for (i, unit) in units.iter().enumerate() {
        if i != 1 {
            lossy.extend_from_slice(unit);
        }
    }
    let result = heifer_av1_dec::frames(&lossy, &[]).and_then(|fs| {
        let mut dec = Decoder::new();
        for f in &fs {
            let _ = dec.decode(f)?;
        }
        Ok(())
    });
    assert!(
        result.is_err(),
        "dropping temporal unit 1 should fail instead of reading a stale reference slot"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
