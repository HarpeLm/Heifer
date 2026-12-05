# heifer-av1-enc

Pure-Rust AV1 intra encoder for AVIF still images. No C, no `unsafe`, runs in WebAssembly. The
pictures are reconstructed with the code of
[`heifer-av1-dec`](https://crates.io/crates/heifer-av1-dec), so the decoder reproduces them
exactly.

Part of [Heifer](https://github.com/HarpeLm/Heifer). To write AVIF files, use the
[`heifer`](https://crates.io/crates/heifer) crate.

Licensed under MIT or Apache-2.0, at your option.
