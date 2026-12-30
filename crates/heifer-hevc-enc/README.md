# heifer-hevc-enc

Pure-Rust HEVC (H.265) encoder for still images and image sequences: Main, Main 10 and Range
Extensions profiles, 8 to 10 bits, 4:0:0 / 4:2:0 / 4:2:2 / 4:4:4 / lossless GBR, P and
hierarchical B-frames (`SequenceEncoder`, TMVP, per-slice QP offsets), `SpeedPreset` presets,
blocks of 4×4 to 64×64, prediction modes and transform splits chosen by rate-distortion cost, RDOQ,
sign data hiding, transform skip, SAO. At equal quality, its files are about 5% smaller than
x265's `medium` preset and 3% smaller than `slow`. No C, no `unsafe`, runs in
WebAssembly. The pictures are reconstructed with the code of
[`heifer-hevc-dec`](https://crates.io/crates/heifer-hevc-dec), so the decoder reproduces them
exactly.

Part of [Heifer](https://github.com/memsafe-codecs/Heifer). To write HEIC files, use the
[`heifer`](https://crates.io/crates/heifer) crate.

```rust
use heifer_hevc_enc::encoder::{EncoderConfig, Planes, encode_picture};

let planes = Planes { y: &luma, chroma: Some((&cb, &cr)) };
let picture = encode_picture(width, height, planes, &EncoderConfig { qp: 24, ..Default::default() })?;
std::fs::write("picture.h265", picture.annex_b())?; // decodable by ffmpeg
```

HEVC is covered by patents; you are responsible for any licensing your use requires.

Licensed under MIT or Apache-2.0, at your option.
