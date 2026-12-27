//! Decodes the still picture of each HEVC Annex B file on one thread, the way a HEIC file is read:
//! what `scripts/speed-check.sh` counts the instructions of.
//!
//! Usage: cargo run --release -p heifer-hevc-dec --example still -- <in.h265>...

use heifer_hevc_dec::decoder::{DecodeOptions, DecodeWorkspace, decode_picture_view_into};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = DecodeOptions::new().with_max_threads(1);
    for path in std::env::args().skip(1) {
        let stream = std::fs::read(path)?;
        std::hint::black_box(decode_picture_view_into(
            &stream,
            options,
            &mut DecodeWorkspace::default(),
        )?);
    }
    Ok(())
}
