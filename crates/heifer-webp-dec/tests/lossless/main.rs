//! Lossless images, compared with `dwebp`.

mod cwebp;
mod random;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// SplitMix64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// A WebP file of one chunk.
fn riff(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let padded = payload.len().next_multiple_of(2);
    let mut file = b"RIFF".to_vec();
    file.extend((padded as u32 + 12).to_le_bytes());
    file.extend(b"WEBP");
    file.extend(id);
    file.extend((payload.len() as u32).to_le_bytes());
    file.extend(payload);
    file.resize(20 + padded, 0);
    file
}

/// The RGBA pixels that `dwebp` decodes from a file, or `None` when it refuses it.
fn dwebp(dir: &Path, file: &[u8]) -> Option<Vec<u8>> {
    let input = dir.join("in.webp");
    std::fs::write(&input, file).unwrap();
    let output = Command::new("dwebp")
        .arg(&input)
        .args(["-quiet", "-pam", "-o", "-"])
        .stderr(Stdio::null())
        .output()
        .unwrap();
    if !output.status.success() {
        return None;
    }
    let end = b"ENDHDR\n";
    let at = output.stdout.windows(end.len()).position(|w| w == end)?;
    Some(output.stdout[at + end.len()..].to_vec())
}

fn has_tool(name: &str) -> bool {
    let found = Command::new(name).arg("-version").output().is_ok();
    if !found {
        eprintln!("skipped: {name} not found");
    }
    found
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fnv(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01B3)
    })
}
