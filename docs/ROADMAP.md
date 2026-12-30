# Roadmap

heifer is a pure-Rust HEIC, AVIF and WebP decoder and encoder. The goal is not to copy every codec of
libheif: it is to be the best library for HEVC- and AV1-coded HEIF files, with a small wasm build,
no C toolchain and a permissive licence.

This roadmap lists the work that closes real gaps against libheif without changing that promise.
Items are ordered by user impact.

## Status

- Latest release: heifer 1.12.1 on crates.io and heifer-js 1.12.1 on npm (with the
  `heifer-js/heic2any` and `heifer-js/heic-to` drop-ins) — full HEIC + AVIF decoding and encoding
  (`avif-encoder`), WebP and TIFF (`webp`, `webp-encoder`, `tiff`, `tiff-encoder`), colour
  management (RGB/Gray/CMYK/Lab ICC profiles + `unci` CMYK), advanced HDR (`tmap`, `clli`, `mdcv`,
  `HdrImage::tone_map`), HEVC extended precision (up to 16-bit inter), bounded previews
  (`PreviewOptions`, `decode_preview_rgba8`), and WASM (`heifer-js`).
- Decoding: HEVC still images (including `extended_precision_processing_flag` and 14–16-bit inter),
  AV1 still images and sequences (`decoder` + `FrameParser` + §7.16 superres), grids, overlays,
  alpha planes, depth maps, gain maps, uncompressed images (`unci`, incl. CMYK), `.heics`/`.avis`
  sequences (205 HEVC conformance bitstreams match their MD5, MV-HEVC ones included).
- Encoding: HEIC (`4:2:0`, `4:2:2`, `4:4:4`, lossless, alpha, grids, HDR `tmap`/`clli`/`mdcv`,
  `.heics`) and AVIF (`4:2:0`, `4:2:2`, `4:4:4`, lossless GBR, 8/10/12-bit, alpha, RDO
  partitions/modes/transforms, deblocking/CDEF/Wiener+SGR, HDR `tmap`, `.avis` B-frame GOP pyramids
  with multi-ref/compound prediction).
- Conformance: every picture of the 205 official HEVC version 1, Range Extensions and MV-HEVC
  bitstreams (all views decoded in `heifer-hevc-dec`; the high-level `heifer` sequence facade
  decodes the base layer opaque for multi-layer MOV/HEVC tracks). Not supported: screen content
  coding (SCC), SHVC, 3D-HEVC and `separate_colour_plane_flag`.

## Done

### Auxiliary images in the CLI

The CLI extracts the auxiliary images that the library already lists and decodes.

- `--aux` writes every auxiliary image next to the output, as `photo.depth.png`,
  `photo.gain-map.png`, `photo.alpha.png` or `photo.aux-<id>.png`.
- `--depth` and `--gain-map` select one type.
- Richer `info`: auxiliary images with their URN, size and bit depth, depth metadata, gain map
  metadata and IPTC presence.

### Encoding options in the CLI

The CLI now codes HEIC in 4:2:0, 4:4:4 or lossless, with the default unchanged.

- `--format 420|444|lossless`.
- `--lossless` as a shortcut.

### Uncompressed images (`unci`)

Decode ISO/IEC 23001-17 uncompressed items, as primary images and as auxiliary images (depth
maps, alpha planes, gain maps). This is the one deliberate exception to heifer being an HEVC
codec: VVC, AVC, JPEG and JPEG 2000 stay out of scope.

- Parse the `uncC` frame configuration and the `cmpd` component descriptions.
- Support one to four unsigned components of 1 to 16 bits, the component, pixel, row, mixed and
  tile-component interleave modes, tiles, 4:2:2 / 4:2:0 / 4:1:1 subsampling, and the alignment
  fields.
- Refuse blocks, floating-point or signed samples, little-endian samples and generic compression
  (`cmpC`) with a clear `Unsupported` error.

### IPTC metadata (#4)

- Bounded IPTC-IIM parser: `read_iptc`, `item_iptc` and `Iptc`, from an `iptc` item or EXIF.
- Writing (`0.11.0`): `Metadata::iptc` and `Metadata::with_iptc`, stored as an `iptc` item by
  `encode_with_metadata` and its variants, or added directly with `HeifWriter::add_iptc`.
  Re-encoding a photo keeps its IPTC.

### Decoding from a reader (#5)

- `decode_reader`, `decode_reader_with_options` and `read_metadata_reader` over
  `Read + Seek`, reading only the boxes and item data a call needs.
- The slice API is unchanged; the decode fuzzer checks that both paths agree.

### Region annotations (`rgan`)

- `read_regions` / `item_regions` with every geometry and the `udes` descriptions, and
  `HeifWriter::add_region_item` to write them.

### Image sequences and encoding presets (`0.5`–`0.7.0`)

- Decoding: P and B frames (DPB, merge/AMVP, TMVP, bi-prediction, weighted prediction, long-term
  references, explicit RDPCM), display order (`ctts`), auxiliary alpha sequence tracks (`auxl`);
  114 conformance streams (7115 pictures) match their MD5.
- Encoding: `.heics` sequences (`encode_sequence`, `encode_sequence_to_size`),
  hierarchical B-frames, TMVP, per-slice QP offsets,
  `ctts` v0 + `edts`/`elst` edit lists (`PTS >= DTS`), alpha auxiliary tracks (`auxi`/`auxl`),
  4:2:2 / 4:4:4 / lossless & 10-bit formats, `EncodeSpeed` (`Fast`/`Medium`/`Slow`), and full
  CLI support (`--speed`, `--keyframe-interval`, `--b-frames`, `--fps`, `frames/*.png out.heics`).
- Size targets (`encode_to_size`, `--max-size`) and 4:2:2 encoding for stills and sequences.
- Fuzz targets covering container and HEVC sequence decoding, B-frame reordering, TMVP and
  sequence round trips.

### Header-only info, lazy `image` decoder, and pre-1.0 hardening

- `read_info` / `item_info` / `read_info_reader` + `decode_reader_rgba8` (`FileKind`,
  `ImageInfo`), reading post-transform dimensions, bit depth, alpha presence and container kind
  without decoding pixel payloads.
- Lazy `HeifDecoder` and seekable `HookDecoder`: header-only construction, `image::Limits`
  enforced before decoding, and 8-bit `decode_rgba8` fast path.
- Pre-1.0 API hardening: `#[non_exhaustive]` on `Error`, `ReadError`, `Options`, `EncodeOptions`,
  `Metadata` (with builders `new()` / `with_*`) and `DepthRepresentation`; differential fuzz targets
  `info` and `image_decoder`.

### Bounded previews, fast still encoding, and ISO 21496-1 gain map reader (`0.9.0`)

- Bounded-memory tile-by-tile preview decoding (`PreviewOptions`, `decode_preview_rgba8`,
  `decode_reader_preview_rgba8`) for large grids (48–200 MP), servers, and WASM.
- `decode_reader_srgb_rgba8` and `Options::with_fallback_to_coded_color(bool)`.
- `read_gain_map` / `read_gain_map_with_options` extended to ISO 21496-1 (`tmap`) in addition to
  Apple (`urn:com:apple:photo:2020:aux:hdrgainmap`), with crate-root re-exports.
- Still-image `EncodeSpeed::Fast` / `Slow` wired up in `heifer-hevc-enc` (`12 MP` q=75 `371 ms`
  vs `806 ms` in `Medium`) plus safe-Rust encoder/decoder hot-loop optimizations.

### `heifer 1.0.0` (#18, #19)

- Public API audit (`#[non_exhaustive]`, builders, re-exports, error types), `docs.rs` pass with
  `-D warnings` across feature combinations, and real-world integration checks before locking
  SemVer.

### AVIF encoding and decoding (`1.1.0`–`1.3.0`)

A pure-Rust AV1 encoder, `heifer-av1-enc`, behind the `avif-encoder` feature and
`EncodeOptions::with_codec(EncodeCodec::Av1)` (and `image::ImageEncoder` via `HeifEncoder`); `.avif`
and `.avis` output in the CLI. Encoded still pictures and P/B-frame sequences decode bit-exactly
with `heifer-av1-dec` and `dav1d`.

- Done:
  - Formats & bit depths: 8, 10 and 12 bits; 4:2:0, 4:2:2, 4:4:4, monochrome and lossless (GBR
    `base_q_idx = 0`, WHT 4×4); alpha as an auxiliary `av01` item; `av1C`, `avif`, `avis`,
    `msf1`, and `miaf` brands in `heifer-isobmff`.
  - Encoder compression & speed: all directional/non-directional intra modes, CfL, angle delta,
    filter intra and intra edge filtering; RDO adaptive partitions (64×64 down to 4×4 including
    rectangular/AB/4-way); `tx_mode_select` across DCT/ADST/FLIPADST/IDTX/sub-blocks;
    deblocking, CDEF, and Wiener/SGR loop restoration; `EncodeSpeed::{Fast, Medium, Slow}`;
    fast integer butterfly forward transforms and parallel multi-tile encoding (`threads` /
    `with_max_threads`).
  - Inter-frame `.avis` encoding (`SequenceEncoder`): `LAST`/`GOLDEN`/`BWDREF`/`ALTREF` multi-ref
    P-frames and hierarchical 4-frame B-frame mini-GOP pyramids (`encode_gop`, `show_frame = false` +
    `show_existing_frame` OBUs, compound average prediction, parallel leaf B-frames and color/alpha
    encoding), plus `avifdec` sync-sample sequence header conformance.
  - High-level AVIF features: HDR gain maps (`encode_hdr`, `encode_hdr_with_metadata` with ISO
    21496-1 `tmap`), `.avis` image sequences with alpha (`encode_sequence`, `encode_sequence_to_size`,
    `read_sequence`, `decode_sequence`, `decode_sequence_frame`, CLI and `HeifSequenceDecoder`),
    and `HeifEncoder` (`EncodeCodec::Av1`, 8-bit and 12-bit from 16-bit input).
  - Decoder (`heifer-av1-dec`): full inter-frame sequence decoding (`Decoder` + incremental
    `FrameParser` for `.avis`) and AV1 §7.16 horizontal super-resolution upscaling (`superres`).
- `.avis` inter compression (`1.3.0`, #28): inherited CDFs (`primary_ref_frame`), `skip_mode`, and
  inter TX splitting.

### WebP encoding and decoding (`1.10.0`)

Two new crates, `heifer-webp-dec` and `heifer-webp-enc`, behind the `webp` and `webp-encoder`
features, off by default until they have been fuzzed and released once.

- Decoding: lossy (VP8), lossless (VP8L), alpha and animations, with the exact pixels of libwebp.
- Encoding: the same, with the four speed presets, ICC, EXIF and XMP. Files do not depend on the
  number of threads.
- Library, `HeifEncoder` and CLI. WebP files have no regions, thumbnails, gain maps or HDR, and their
  metadata cannot be edited without encoding again.

## Next

### Product consolidation

The codec and container foundations are mature. The next phase focuses on reducing adoption
friction rather than adding another large codec subsystem:

- keep `heifer`, the CLI and npm releases aligned at the same version;
- test the npm/WASM build and Node API in CI, not only during releases;
- keep compatibility, resource-limit and migration documentation current;
- grow the set of real-device fixtures, especially recent iPhone, Pixel, Samsung and Xiaomi files;
- turn successful `libheif-rs` migrations into small, maintained integration examples.

### 1. Real files from recent devices

- iPhone 15/16 photos from iOS 18 (the files other web decoders reject), Pixel, recent Samsung
  and Xiaomi, ProRAW-adjacent HEIC.
- Every new fixture becomes a regression test. Contributions welcome in [#41](https://github.com/memsafe-codecs/Heifer/issues/41).

### 2. OSS-Fuzz (#22)

- Continuous fuzzing on Google's infrastructure, on top of the local fuzzing.

### 3. AVIF decoding speed

- `heifer-av1-dec` matches dav1d's output. Against dav1d 1.5.5 with its NEON assembly on an Apple M5
  (December 2026, [measurements](AVIF_DECODE_PERF_EXPERIMENTS.md)), geometric means:
  - stills take 5% more time on one thread, and 6 to 8% less on four and ten threads, over 24
    pictures: 8 and 10 bits, 4:4:4, film grain, lossless. Without loop restoration they are 3%
    behind on one thread; with it, 10%
    ([#44](https://github.com/memsafe-codecs/Heifer/issues/44), [#45](https://github.com/memsafe-codecs/Heifer/issues/45));
  - sequences given to `Decoder::decode_ahead`, over 8 clips, take 34% more cycles on one thread, as
    long on four and 8% longer on ten.
- No x86-64 measurement yet, where dav1d has AVX2 and AVX-512 code ([#43](https://github.com/memsafe-codecs/Heifer/issues/43)).

### 4. Single-thread hot loops

- Multi-threaded HEIC decoding is already faster than libheif. Remaining single-thread hotspots
  (such as `residual_coding`, [#47](https://github.com/memsafe-codecs/Heifer/issues/47)) remain targets for further gains without `unsafe`.

### 5. Smaller items

- WebP: less memory for the lossless `Slow` preset on very large images, and WebP in heifer-js.
- Advanced HEVC encoder parameters for users who need them.

## Out of scope

These codecs and features belong to other libraries. Adding them to the core would break the
pure-Rust, lightweight HEVC/AV1/WebP promise.

- VVC / H.266, AVC / H.264: no mature pure-Rust implementation.
- JPEG and JPEG 2000 inside HEIF.

The target is a credible HEIC and AVIF alternative to libheif, not a libheif clone.
