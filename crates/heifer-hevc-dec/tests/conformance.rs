//! Official HEVC conformance bitstreams (ITU-T H.265.1), listed in `conformance.txt` with the MD5 of
//! their decoded pictures.
//!
//! - `conformance_bitstreams` decodes the first picture of each stream and checks its in-stream
//!   decoded picture hash (MD5/CRC/checksum) when present. The sequence decoder must give the same.
//! - `conformance_sequences` decodes every picture of each stream, and every layer of the MV-HEVC
//!   ones, in display order on 1 and 4 threads, one by one and several at once. It compares the pictures with the MD5 of the list,
//!   and checks the hash of each picture that has one in a suffix SEI.
//!
//! Run `scripts/fetch-conformance.sh` first. Streams that are missing are skipped, unless
//! `HEIFER_REQUIRE_CONFORMANCE` is set (as in CI): then each stream of the list must be there.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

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

fn feed_frame(hasher: &mut Md5Hasher, frame: &Frame, scratch: &mut Vec<u8>) {
    let num_planes = if frame.chroma_format == 0 { 1 } else { 3 };
    // One size of sample for the whole file, even with 8 bits in luma only.
    let wide = frame.bit_depth[..num_planes.min(2)]
        .iter()
        .any(|&bits| bits > 8);
    for c in 0..num_planes {
        let (w, h) = (frame.widths[c] as usize, frame.heights[c] as usize);
        let samples = &frame.planes[c][..w * h];
        scratch.clear();
        if wide {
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

/// A stream of `conformance.txt`.
struct Stream {
    name: &'static str,
    path: PathBuf,
    /// MD5 of the decoded pictures of each layer.
    md5: Vec<&'static str>,
}

/// The `.bit` or `.bin` file somewhere in `dir`.
fn find_stream(dir: &Path) -> Option<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .collect();
    paths.sort();
    paths.into_iter().find_map(|path| {
        if path.is_dir() {
            return find_stream(&path);
        }
        // Some archives hold the metadata files of macOS: `._name.bit`.
        let hidden = path.file_name()?.to_str()?.starts_with('.');
        let stream = matches!(path.extension()?.to_str()?, "bit" | "bin");
        (stream && !hidden).then_some(path)
    })
}

/// The streams of the list, or `None` to skip the test when there is none.
fn conformance_streams() -> Option<Vec<Stream>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/conformance");
    let mut streams = Vec::new();
    let mut missing = Vec::new();
    for line in include_str!("conformance.txt").lines() {
        if line.starts_with('#') {
            continue;
        }
        let mut fields = line.split(' ');
        let name = fields.next().unwrap().rsplit('/').next().unwrap();
        let md5: Vec<&str> = fields.collect();
        assert!(!md5.is_empty(), "{name}: no MD5 in the list");
        match find_stream(&dir.join(name)) {
            Some(path) => streams.push(Stream { name, path, md5 }),
            None => missing.push(name),
        }
    }
    if !missing.is_empty() {
        let message = format!(
            "{} of {} streams are not in {} (run scripts/fetch-conformance.sh): {}",
            missing.len(),
            missing.len() + streams.len(),
            dir.display(),
            missing.join(", ")
        );
        assert!(
            std::env::var_os("HEIFER_REQUIRE_CONFORMANCE").is_none(),
            "{message}"
        );
        eprintln!("skipping: {message}");
    }
    (!streams.is_empty()).then_some(streams)
}

/// Runs `test` on every stream, a few at a time: some take seconds.
fn for_each_stream<T: Send>(streams: &[Stream], test: impl Fn(&Stream) -> T + Sync) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while let Some(stream) = streams.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let result = test(stream);
                    results.lock().unwrap().push(result);
                }
            });
        }
    });
    results.into_inner().unwrap()
}

#[test]
fn conformance_bitstreams() {
    let Some(streams) = conformance_streams() else {
        return;
    };
    let options = DecodeOptions::new()
        .with_verify_hash(true)
        .with_max_threads(4);
    let results = for_each_stream(&streams, |stream| {
        let data = std::fs::read(&stream.path).unwrap();
        let (picture, check) =
            decode_picture_checked(&data, options).map_err(|e| format!("{}: {e}", stream.name))?;
        // The MD5 of the list are those of the sequence decoder: both must agree.
        let first = SequenceDecoder::new(options)
            .decode(access_units(&data)[0])
            .map_err(|e| format!("{}: as a sequence: {e}", stream.name))?;
        if picture.planes != first.planes {
            return Err(format!("{}: not the picture of the sequence", stream.name));
        }
        Ok(matches!(check, HashCheck::Verified(_)))
    });
    let failures: Vec<&String> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    assert!(failures.is_empty(), "{failures:#?}");
    let verified = results.iter().filter(|r| **r == Ok(true)).count();
    eprintln!(
        "first pictures: {} decoded, {verified} of them verified by SEI hash",
        results.len()
    );
}

/// What [`decode`] found in a stream.
struct Decoded {
    /// MD5 of the pictures of each layer.
    md5: Vec<String>,
    /// Access units decoded, and those whose base layer has a hash, which matched.
    pictures: usize,
    verified: usize,
}

/// Decodes a stream in display order: its base layer, or `all_layers`. With `ahead`, pictures start
/// before those that they refer to are finished.
fn decode(data: &[u8], threads: usize, all_layers: bool, ahead: bool) -> Result<Decoded, String> {
    let options = DecodeOptions::new()
        .with_verify_hash(true)
        .with_max_threads(threads);
    let mut decoder = SequenceDecoder::new(options);
    let mut hashers: Vec<Md5Hasher> = Vec::new();
    let mut scratch = Vec::new();
    let mut feed = |layer: usize, frame: &Frame| {
        while hashers.len() <= layer {
            hashers.push(Md5Hasher::new());
        }
        feed_frame(&mut hashers[layer], frame, &mut scratch);
    };
    let (mut pictures, mut verified) = (0, 0);
    let units = access_units(data);
    for (i, unit) in units.iter().enumerate() {
        while ahead
            && let Some(next) = units.get(i + decoder.pictures_ahead())
            && decoder.decode_ahead(next)
        {}
        let decoded = if all_layers {
            decoder.decode_layers_in_display_order(unit).map(|units| {
                for layer in units.iter().flatten() {
                    feed(usize::from(layer.layer_id), &layer.frame);
                }
            })
        } else {
            decoder
                .decode_in_display_order(unit)
                .map(|frames| frames.iter().for_each(|frame| feed(0, frame)))
        };
        match decoded {
            Ok(()) => {
                pictures += 1;
                verified += usize::from(decoder.last_hash_check() != HashCheck::NotChecked);
            }
            // RASL pictures of the first random access point are not output (§8.1.3).
            Err(Error::Unimplemented(what)) if what.contains("RASL") => {}
            Err(e) => return Err(format!("picture {i}: {e}")),
        }
    }
    for layer in decoder.flush_layers().iter().flatten() {
        feed(usize::from(layer.layer_id), &layer.frame);
    }
    for frame in decoder.flush() {
        feed(0, &frame);
    }
    Ok(Decoded {
        md5: hashers.into_iter().map(Md5Hasher::finish_hex).collect(),
        pictures,
        verified,
    })
}

#[test]
#[cfg_attr(debug_assertions, ignore = "takes too long without --release")]
fn conformance_sequences() {
    let Some(streams) = conformance_streams() else {
        return;
    };
    let results = for_each_stream(&streams, |stream| {
        let data = std::fs::read(&stream.path).unwrap();
        let mut counts = (0, 0);
        // The rows of CTBs of large pictures are decoded side by side on several threads.
        for threads in [1, 4] {
            for (all_layers, ahead) in [(false, false), (true, false), (false, true)] {
                if all_layers && stream.md5.len() == 1 || ahead && threads == 1 {
                    continue;
                }
                let context = format!(
                    "{}, {threads} threads, all layers: {all_layers}, ahead: {ahead}",
                    stream.name
                );
                let decoded = decode(&data, threads, all_layers, ahead)
                    .map_err(|e| format!("{context}: {e}"))?;
                let expected = if all_layers {
                    &stream.md5[..]
                } else {
                    &stream.md5[..1]
                };
                if decoded.md5 != expected {
                    return Err(format!("{context}: {:?}, not {expected:?}", decoded.md5));
                }
                counts = (decoded.pictures, decoded.verified);
            }
        }
        Ok(counts)
    });
    let failures: Vec<&String> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    assert!(failures.is_empty(), "{failures:#?}");
    let count = |of: fn(&(usize, usize)) -> usize| results.iter().flatten().map(of).sum::<usize>();
    eprintln!(
        "sequences: {} streams match their MD5 on 1 and on 4 threads, {} of them on every layer; \
         {} access units, {} of them also verified by SEI hash",
        streams.len(),
        streams.iter().filter(|s| s.md5.len() > 1).count(),
        count(|c| c.0),
        count(|c| c.1),
    );
}
