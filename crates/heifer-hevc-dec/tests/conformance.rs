//! Official HEVC conformance bitstreams (ITU-T H.265.1).
//!
//! - `conformance_bitstreams` decodes the first picture of each stream and checks its in-stream
//!   decoded picture hash (MD5/CRC/checksum) when present.
//! - `conformance_sequences` decodes every picture of each stream in display order
//!   (`decode_in_display_order` + `flush`) on 1 and 4 threads, checks every in-stream Suffix SEI
//!   decoded picture hash, verifies determinism between 1 and 4 threads, and checks the full YUV
//!   output MD5 against the reference `.md5` file shipped with the stream when available.
//!
//! Run `scripts/fetch-conformance.sh` first; skipped otherwise unless `HEIFER_REQUIRE_CONFORMANCE`
//! is set (as in CI).

use std::path::{Path, PathBuf};

use heifer_hevc_dec::Error;
use heifer_hevc_dec::decoder::{DecodeOptions, HashCheck, decode_picture_checked};
use heifer_hevc_dec::nal::access_units;
use heifer_hevc_dec::recon::Frame;
use heifer_hevc_dec::sequence::SequenceDecoder;

/// Streaming RFC 1321 MD5 hasher (constant memory for multi-hundred-MB YUV sequences).
struct Md5Hasher {
    state: [u32; 4],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
    k: [u32; 64],
}

impl Md5Hasher {
    fn new() -> Self {
        Self {
            state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
            buf: [0; 64],
            buf_len: 0,
            total_len: 0,
            k: core::array::from_fn(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32),
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().expect("64 bytes");
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, chunk: &[u8; 64]) {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
            5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        let m: [u32; 16] = core::array::from_fn(|i| {
            u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().expect("4 bytes"))
        });
        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(self.k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        self.state = [
            self.state[0].wrapping_add(a),
            self.state[1].wrapping_add(b),
            self.state[2].wrapping_add(c),
            self.state[3].wrapping_add(d),
        ];
    }

    fn finish_hex(mut self) -> String {
        let bits = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buf_len != 56 {
            let n = if self.buf_len < 56 {
                56 - self.buf_len
            } else {
                64 - self.buf_len
            };
            let zeros = [0u8; 64];
            self.update(&zeros[..n]);
        }
        self.update(&bits.to_le_bytes());
        let mut out = String::with_capacity(32);
        for s in self.state {
            for b in s.to_le_bytes() {
                out.push_str(&format!("{b:02x}"));
            }
        }
        out
    }
}

fn md5_hex(bytes: &[u8]) -> String {
    let mut h = Md5Hasher::new();
    h.update(bytes);
    h.finish_hex()
}

fn feed_frame(hasher: &mut Md5Hasher, frame: &Frame, scratch: &mut Vec<u8>) {
    let num_planes = if frame.chroma_format == 0 { 1 } else { 3 };
    for c in 0..num_planes {
        let (w, h) = (frame.widths[c] as usize, frame.heights[c] as usize);
        let samples = &frame.planes[c][..w * h];
        let bd = frame.bit_depth[usize::from(c > 0)];
        scratch.clear();
        if bd > 8 {
            scratch.reserve(samples.len() * 2);
            for &v in samples {
                scratch.extend_from_slice(&v.to_le_bytes());
            }
        } else {
            scratch.reserve(samples.len());
            for &v in samples {
                scratch.push(v as u8);
            }
        }
        hasher.update(scratch);
    }
}

fn conformance_streams() -> Option<Vec<(String, PathBuf)>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/conformance");
    let require = std::env::var_os("HEIFER_REQUIRE_CONFORMANCE").is_some();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => {
            if require {
                panic!(
                    "HEIFER_REQUIRE_CONFORMANCE is set but {} was not found (run scripts/fetch-conformance.sh)",
                    dir.display()
                );
            }
            eprintln!(
                "skipping: {} not found (run scripts/fetch-conformance.sh)",
                dir.display()
            );
            return None;
        }
    };
    let mut streams = Vec::new();
    for entry in entries.flatten().filter(|e| e.path().is_dir()) {
        let mut stack = vec![entry.path()];
        let mut found = None;
        while let Some(p) = stack.pop() {
            for f in std::fs::read_dir(&p).into_iter().flatten().flatten() {
                let path = f.path();
                if path.is_dir() {
                    stack.push(path);
                } else if matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("bit" | "bin")
                ) {
                    found = Some(path);
                }
            }
        }
        if let Some(path) = found {
            let name = entry.file_name().to_string_lossy().into_owned();
            streams.push((name, path));
        }
    }
    streams.sort_by(|a, b| a.0.cmp(&b.0));
    if require && streams.is_empty() {
        panic!(
            "HEIFER_REQUIRE_CONFORMANCE is set but no conformance bitstreams were found in {}",
            dir.display()
        );
    }
    Some(streams)
}

fn is_hex_md5(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_md5_line(line: &str) -> Option<(String, &str)> {
    // BSD format: MD5 (<file>) = <32hex>
    if let Some(rest) = line.strip_prefix("MD5")
        && let Some((fname_part, hash_part)) = rest.trim_start().split_once('=')
        && let Some(fname) = fname_part
            .trim()
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
    {
        let h = hash_part.trim();
        if is_hex_md5(h) {
            return Some((h.to_ascii_lowercase(), fname.trim()));
        }
    }
    // GNU/bare format: <32hex> [ [*]<file>]
    let mut parts = line.splitn(2, |c: char| c.is_ascii_whitespace());
    let h = parts.next()?;
    if !is_hex_md5(h) {
        return None;
    }
    let fname = parts
        .next()
        .map(|s| s.trim().strip_prefix('*').unwrap_or(s.trim()))
        .unwrap_or("");
    Some((h.to_ascii_lowercase(), fname))
}

fn find_yuv_md5(dir: &Path, bit_md5: &str) -> Option<String> {
    let mut md5_files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        for f in std::fs::read_dir(&p).into_iter().flatten().flatten() {
            let path = f.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // Skip macOS AppleDouble metadata files (e.g. ._PS_B_VIDYO_3_yuv.md5).
            if name.starts_with("._") {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) == Some("md5") {
                md5_files.push(path);
            }
        }
    }
    md5_files.sort();
    for path in md5_files {
        let bytes = std::fs::read(&path).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((hex, fname)) = parse_md5_line(line) else {
                continue;
            };
            if hex == bit_md5 {
                continue;
            }
            let lower = fname.to_ascii_lowercase();
            if [".bit", ".bin", ".zip", ".txt", ".265", ".hevc"]
                .iter()
                .any(|ext| lower.ends_with(ext))
            {
                continue;
            }
            return Some(hex);
        }
    }
    None
}

#[test]
fn conformance_bitstreams() {
    let Some(streams) = conformance_streams() else {
        return;
    };
    let (mut verified, mut unchecked, mut unsupported) = (0, 0, 0);
    let mut failures = Vec::new();
    for (name, path) in &streams {
        let data = std::fs::read(path).unwrap();
        let options = DecodeOptions::new()
            .with_verify_hash(true)
            .with_max_threads(4);
        match decode_picture_checked(&data, options) {
            Ok((_, HashCheck::Verified(_))) => verified += 1,
            Ok((_, HashCheck::NotChecked)) => unchecked += 1,
            Err(Error::Unimplemented(_)) => unsupported += 1,
            Err(e) => failures.push(format!("{name}: {e}")),
        }
    }
    eprintln!(
        "conformance: {verified} verified by hash, {unchecked} without hash, {unsupported} unsupported"
    );
    assert!(failures.is_empty(), "failures:\n{}", failures.join("\n"));
    assert_eq!(unsupported, 0, "unexpected unsupported bitstreams");
    assert!(
        verified > 0,
        "expected at least one hash-verified bitstream"
    );
}

/// Decodes every picture of each conformance bitstream in display order with `SequenceDecoder`,
/// checking in-stream Suffix SEI hashes, 1T/4T determinism, and reference YUV `.md5` files.
#[test]
fn conformance_sequences() {
    let Some(streams) = conformance_streams() else {
        return;
    };
    let (mut passed, mut md5_verified, mut unsupported) = (0usize, 0usize, 0usize);
    let (mut pictures, mut sei_verified, mut sei_unchecked) = (0usize, 0usize, 0usize);
    let mut failures = Vec::new();
    let mut scratch = Vec::new();

    for (name, path) in &streams {
        let data = std::fs::read(path).unwrap();
        let bit_md5 = md5_hex(&data);
        let stream_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/conformance")
            .join(name);
        let expected_yuv_md5 = find_yuv_md5(&stream_dir, &bit_md5);
        let mut ok = true;
        let mut hash_1t = None;
        let mut md5_ok_all = expected_yuv_md5.is_some();

        // The rows of CTBs of large pictures are decoded side by side on several threads.
        for threads in [1, 4] {
            let mut decoder = SequenceDecoder::new(
                DecodeOptions::new()
                    .with_verify_hash(true)
                    .with_max_threads(threads),
            );
            let mut hasher = Md5Hasher::new();
            let mut output_frames = 0usize;
            for (i, unit) in access_units(&data).into_iter().enumerate() {
                match decoder.decode_in_display_order(unit) {
                    Ok(frames) => {
                        pictures += 1;
                        match decoder.last_hash_check() {
                            HashCheck::Verified(_) => sei_verified += 1,
                            HashCheck::NotChecked => sei_unchecked += 1,
                        }
                        for frame in &frames {
                            feed_frame(&mut hasher, frame, &mut scratch);
                            output_frames += 1;
                        }
                    }
                    // RASL pictures of the first random access point are not output (§8.1.3).
                    Err(Error::Unimplemented(what)) if what.contains("RASL") => continue,
                    Err(Error::Unimplemented(_)) => {
                        unsupported += 1;
                        ok = false;
                        md5_ok_all = false;
                        break;
                    }
                    Err(e) => {
                        failures.push(format!("{name}: {threads} threads, picture {i}: {e}"));
                        ok = false;
                        md5_ok_all = false;
                        break;
                    }
                }
            }
            if !ok {
                break;
            }
            for frame in decoder.flush() {
                feed_frame(&mut hasher, &frame, &mut scratch);
                output_frames += 1;
            }
            if output_frames == 0 {
                failures.push(format!("{name}: {threads} threads: no output frames"));
                ok = false;
                md5_ok_all = false;
                break;
            }
            let actual_md5 = hasher.finish_hex();
            if threads == 1 {
                hash_1t = Some(actual_md5.clone());
            } else if hash_1t.as_deref() != Some(actual_md5.as_str()) {
                failures.push(format!(
                    "{name}: 4 threads MD5 {actual_md5} != 1 thread MD5 {}",
                    hash_1t.as_deref().unwrap_or("")
                ));
                ok = false;
                md5_ok_all = false;
            }
            if let Some(expected) = &expected_yuv_md5
                && actual_md5 != *expected
            {
                failures.push(format!(
                    "{name}: {threads} threads: YUV MD5 mismatch ({output_frames} frames): got {actual_md5}, expected {expected}"
                ));
                ok = false;
                md5_ok_all = false;
            }
        }
        passed += usize::from(ok);
        md5_verified += usize::from(ok && md5_ok_all);
    }
    eprintln!(
        "sequences: {passed} streams ({md5_verified} verified by YUV MD5), {pictures} decoded pictures ({sei_verified} verified by SEI hash, {sei_unchecked} without SEI hash), {unsupported} unsupported"
    );
    assert!(failures.is_empty(), "failures:\n{}", failures.join("\n"));
    assert_eq!(unsupported, 0, "unexpected unsupported sequences");
    assert!(
        md5_verified > 0,
        "expected at least one YUV-MD5-verified stream"
    );
}
