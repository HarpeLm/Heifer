//! Images with an alpha plane, and animations.

mod alpha;
mod animation;
// Another test uses the rest of it.
#[allow(dead_code)]
#[path = "../lossy_support/mod.rs"]
mod lossy_support;

use std::path::{Path, PathBuf};
use std::process::Command;

use lossy_support::{Features, Rng, random_stream};

const MAX_PIXELS: u64 = 1 << 20;

fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    out.resize(out.len().next_multiple_of(2), 0);
    out
}

/// A file of these chunks, after a `VP8X` one.
fn extended(flags: u8, width: u32, height: u32, chunks: &[Vec<u8>]) -> Vec<u8> {
    let mut header = vec![flags, 0, 0, 0];
    header.extend(&(width - 1).to_le_bytes()[..3]);
    header.extend(&(height - 1).to_le_bytes()[..3]);
    let body = [chunk(b"VP8X", &header), chunks.concat()].concat();
    let mut out = b"RIFF".to_vec();
    out.extend((body.len() as u32 + 4).to_le_bytes());
    out.extend(b"WEBP");
    out.extend(body);
    out
}

/// A lossless stream without its header: no transform, and codes of 8 bits for the channels.
fn lossless_stream(pixels: &[[u8; 4]]) -> Vec<u8> {
    let (mut out, mut used) = (Vec::new(), 0);
    let mut put = |value: u32, count: u32| {
        for i in 0..count {
            if used % 8 == 0 {
                out.push(0);
            }
            *out.last_mut().unwrap() |= ((value >> i & 1) as u8) << (used % 8);
            used += 1;
        }
    };
    // No transform, colour cache nor groups.
    put(0, 3);
    for _ in 0..4 {
        // The only code length is 8, the twelfth of the list, and the first 256 symbols have it.
        put(8 << 1, 5);
        (0..11).for_each(|_| put(0, 3));
        put(1, 3);
        put(1 | 3 << 1 | 254 << 4, 12);
    }
    // A single distance.
    put(1, 4);
    for [r, g, b, a] in pixels {
        for channel in [g, r, b, a] {
            put(u32::from(channel.reverse_bits()), 8);
        }
    }
    out
}

/// A `VP8L` chunk; `alpha` is what the header says, whatever the pixels.
fn lossless(width: u32, height: u32, alpha: bool, pixels: &[[u8; 4]]) -> Vec<u8> {
    let bits = (width - 1) | (height - 1) << 14 | u32::from(alpha) << 28;
    let mut data = vec![0x2F];
    data.extend(bits.to_le_bytes());
    data.extend(lossless_stream(pixels));
    chunk(b"VP8L", &data)
}

/// A `VP8 ` chunk of random content.
fn lossy(rng: &mut Rng, width: u32, height: u32) -> Vec<u8> {
    let mut features = Features::random(rng);
    (features.width, features.height) = (width, height);
    chunk(b"VP8 ", &random_stream(rng, &features))
}

/// An `ALPH` chunk of random content, compressed or not, with any filter.
fn random_alpha(rng: &mut Rng, width: u32, height: u32) -> Vec<u8> {
    let mut data = vec![(rng.below(4) << 2) as u8];
    let smooth = rng.chance(50);
    let plane: Vec<u8> = (0..width * height)
        .map(|_| match smooth {
            true => (rng.below(5) as u8).wrapping_sub(2),
            false => rng.next() as u8,
        })
        .collect();
    if rng.chance(50) {
        data.extend(plane);
    } else {
        let pixels: Vec<_> = plane.iter().map(|&alpha| [0, alpha, 0, 0]).collect();
        data[0] |= 1;
        data.extend(lossless_stream(&pixels));
    }
    chunk(b"ALPH", &data)
}

fn installed(tools: &[&str]) -> bool {
    tools.iter().all(|tool| {
        let found = Command::new(tool).arg("-version").output().is_ok();
        if !found {
            eprintln!("skipped: {tool} is not installed");
        }
        found
    })
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The RGBA pixels that `dwebp` decodes from a file, or `None` when it refuses it.
fn dwebp(dir: &Path, file: &[u8]) -> Option<Vec<u8>> {
    let input = dir.join("in.webp");
    std::fs::write(&input, file).unwrap();
    let output = (Command::new("dwebp").arg(&input))
        .args(["-quiet", "-pam", "-o", "-"])
        .output()
        .unwrap();
    let end = b"ENDHDR\n";
    let at = output.stdout.windows(end.len()).position(|w| w == end)?;
    (output.status.success()).then(|| output.stdout[at + end.len()..].to_vec())
}

fn write_pam(path: &Path, width: u32, height: u32, pixels: &[[u8; 4]]) {
    let mut file = format!(
        "P7\nWIDTH {width}\nHEIGHT {height}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n"
    )
    .into_bytes();
    file.extend(pixels.as_flattened());
    std::fs::write(path, file).unwrap();
}

/// Damages a file: cuts it, or changes a few bits, mostly near the start. The canvas keeps its
/// size.
fn damage(rng: &mut Rng, file: &[u8]) -> Vec<u8> {
    let mut bad = file.to_vec();
    if rng.chance(30) {
        bad.truncate(rng.below(file.len() as u32) as usize);
    }
    for _ in 0..rng.below(6) {
        let limit = if rng.chance(50) { 300 } else { bad.len() };
        if limit.min(bad.len()) > 30 {
            let at = 30 + rng.below((limit.min(bad.len()) - 30) as u32) as usize;
            bad[at] ^= 1 << rng.below(8);
        }
    }
    bad
}

/// How many damaged files a test tries: a few, or as many as `HEIFER_WEBP_DAMAGED` says.
fn damaged_files() -> u64 {
    std::env::var("HEIFER_WEBP_DAMAGED").map_or(10_000, |n| n.parse().unwrap())
}

fn fnv(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01B3)
    })
}
