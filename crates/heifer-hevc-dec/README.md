# heifer-hevc-dec

Pure-Rust HEVC (H.265) decoder for HEIF images and image sequences: Main, Main 10, Main Still
Picture and Range Extensions (8–16 bit, 4:0:0 to 4:4:4), tiles, WPP, PCM, scaling lists,
deblocking and SAO, and P and B frames with long-term references (`sequence::SequenceDecoder`,
in decoding or display order). No C, no `unsafe`, runs in WebAssembly.

Part of [Heifer](https://github.com/memsafe-codecs/Heifer). To decode HEIC photos, use the
[`heifer`](https://crates.io/crates/heifer) crate.

```rust
use heifer_hevc_dec::decoder::{DecodeOptions, decode_picture};

let frame = decode_picture(&annex_b_stream, DecodeOptions::default())?;
println!("{}×{}, {}-bit", frame.widths[0], frame.heights[0], frame.bit_depth[0]);
```

On average it is faster than ffmpeg and twelve other software decoders, on Apple, AMD and Intel processors
(since 1.12.0; [method and limits](https://github.com/memsafe-codecs/Heifer/blob/main/docs/HEVC_DECODER.md)):

<picture><source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/memsafe-codecs/Heifer/main/docs/images/heatmap-hevc-decoder-dark.svg"><img src="https://raw.githubusercontent.com/memsafe-codecs/Heifer/main/docs/images/heatmap-hevc-decoder-light.svg" alt="Time of thirteen HEVC decoders divided by that of heifer: all the averages are above 1"></picture>

HEVC is covered by patents; you are responsible for any licensing your use requires.

Licensed under MIT or Apache-2.0, at your option.
