# heifer-av1-enc

Pure-Rust AV1 encoder for AVIF images and `.avis` sequences. No C, no `unsafe`, runs in
WebAssembly.

Supports 8-, 10-, and 12-bit encoding across monochrome, 4:2:0, 4:2:2, 4:4:4, and lossless GBR,
adaptive RDO partitioning (64×64 down to 4×4), directional/non-directional intra modes, CfL,
transform selection, deblocking, CDEF, Wiener/SGR loop restoration, multi-tile threading, and
`SequenceEncoder` (`encode_frame` and `encode_gop` hierarchical B-frame pyramids with multi-reference
and compound prediction). Reconstructed pictures match `heifer-av1-dec` and `dav1d` bit for bit.

Part of [Heifer](https://github.com/memsafe-codecs/Heifer). To write AVIF files, use the
[`heifer`](https://crates.io/crates/heifer) crate.

Licensed under MIT or Apache-2.0, at your option.
