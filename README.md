<div align="center">

<img src="docs/images/logo-rounded.png" alt="heifer" width="320">

<h1>Heifer — Pure-Rust HEIC, HEIF &amp; AVIF Decoder &amp; Encoder</h1>

HEIC, HEIF, AVIF and `.heics` decoding and encoding in pure, safe Rust.<br>
No C, no `libheif`, no `dav1d`. Runs in the browser.

[Demo](https://harpelm.github.io/Heifer/) · [Documentation](https://docs.rs/heifer) · [crates.io](https://crates.io/crates/heifer) · [Changelog](CHANGELOG.md)

</div>

<br>

## At a glance

| | heifer | [`heic`](https://crates.io/crates/heic) | [`rav1d-safe`](https://crates.io/crates/rav1d-safe) | [libheif](https://github.com/strukturag/libheif) (via `libheif-rs`) |
|---|---|---|---|---|
| License | **MIT or Apache-2.0** | AGPL-3.0 or commercial | AGPL-3.0 or commercial | LGPL-3.0 |
| Decodes HEIC | yes | yes | no | yes |
| Decodes AVIF | yes | no | AV1 only | yes |
| Encodes HEIC / AVIF | yes / yes | no / no | no / no | yes / yes, through x265 and aom |
| Language | Rust, no `unsafe` | Rust, no `unsafe` | Rust, no `unsafe` in the main crate | C++ and C codecs |

Speed and quality against these and other decoders and encoders: [benchmarks](docs/BENCHMARKS.md).
The other projects' columns come from their documentation, as of December 2026.

## Why

HEIC is the default photo format on iPhones and many Android phones. Reading it from Rust has
mostly meant binding to `libheif` and `libde265`: a C toolchain, painful cross-compilation, no
`wasm32-unknown-unknown`, and a large C parser in front of untrusted files.

Heifer is an independent implementation of HEIF, HEVC and AV1 in safe Rust
(`#![forbid(unsafe_code)]`), checked against the official conformance bitstreams. It builds
anywhere Rust builds, with nothing to install.

## Features

- **Correct.** Every picture of the 205 official HEVC conformance bitstreams (version 1, Range
  Extensions and MV-HEVC) matches its MD5. Every AV1 item and image of the av1-avif test set matches
  dav1d. CI checks both.
- **Real photos.** iPhone grids, rotation and spatial photos. Samsung 200 MP, Xiaomi, Sony.
- **Safe.** No `unsafe`, size limits against hostile files, fuzzed around the clock.
- **Complete.** Alpha, overlays, crop, rotation, mirror, 8 to 12 bits, EXIF, XMP, ICC, IPTC,
  depth maps, HDR gain maps, conversion to sRGB.
- **Encoder.** HEIC photos and `.heics` sequences with P and B frames, in 4:2:0, 4:2:2, 4:4:4 or
  lossless, 8 or 10 bits.
- **Smaller and faster HEIC files** (1.10). On [66 test pictures](docs/BENCHMARKS.md#heic-encoding-in-1100)
  at equal SSIM, `Slow` files are 6.5% smaller than those of x265 `slow` (0.4% on photos). The new `EncodeSpeed::Fastest` is
  twice as fast as `heic-rs` 0.2.0, with files 21% smaller.
- **AVIF.** AV1 decoding with intra and inter frames, layered images, film grain, every bit depth
  and chroma format. AVIF and `.avis` encoding with the `avif-encoder` feature.
- **WebP** (since 1.10). Lossy, lossless, alpha and animation, decoded and encoded by heifer's own
  codecs, with the `webp` and `webp-encoder` features. Decoded pixels are those of libwebp.
- **TIFF** (since 1.10). Classic and BigTIFF, every page and sample type, on up to 16 bits, decoded and
  encoded by heifer's own codec, with the `tiff` and `tiff-encoder` features.
- **Portable.** Optional `image` crate integration, and a WebAssembly build: reading HEIC takes about
  280 KB, compressed.

## Install

```sh
cargo install heifer-cli
```

```sh
heifer IMG_1234.heic photo.jpg           # convert
heifer photos --to jpg -o converted      # HEIC/HEIF and AVIF files directly in photos
heifer photo.png photo.heic -q 80        # encode
heifer frames/*.png burst.heics --fps 24 # image sequence
heifer info IMG_1234.heic                # size, tiles, camera, metadata
heifer info IMG_1234.heic --json         # the same fields as one JSON array
```

As a library:

```toml
[dependencies]
heifer = "1"
```

Decoding only: `heifer = { version = "1", default-features = false, features = ["heic", "avif"] }`.
Keep only `"avif"` to leave out all HEVC code.

## Usage

Decode:

```rust
let bytes = std::fs::read("photo.heic")?;
let image = heifer::decode(&bytes)?;      // primary image, transforms applied
let rgba: Vec<u8> = image.to_rgba8();

let srgb = heifer::decode_srgb(&bytes)?;  // ICC profile or nclx converted to sRGB
let hdr = heifer::decode_hdr(&bytes)?;    // linear light, gain map applied
```

Encode:

```rust
let options = heifer::EncodeOptions::new().with_quality(80);
let heic = heifer::encode_rgba8(width, height, &rgba, &options)?;
```

`with_speed` trades time for size: `Fastest`, `Fast`, `Medium` (the default), `Thorough` or `Slow`.

Read without decoding pixels:

```rust
let info = heifer::read_info(&bytes)?;      // size, bit depth, alpha
let meta = heifer::read_metadata(&bytes)?;  // EXIF, XMP, IPTC, ICC
```

With the `image` crate (`features = ["image"]`):

```rust
heifer::image_crate::register_image_decoder_hooks();
let img = image::open("photo.heic")?;
```

Limit threads and size when decoding untrusted uploads:

```rust
let options = heifer::Options::new().with_max_threads(1).with_max_pixels(50_000_000);
let image = heifer::decode_with_options(&bytes, &options)?;
```

Coming from `libheif-rs`? See the [migration guide](docs/MIGRATION.md). Compiling for browsers? See the [WebAssembly guide](docs/WASM.md).

## Support

| | Supported |
|---|---|
| Container | `meta` and `mini` boxes, grids, overlays, alpha, auxiliary images, `unci`, `clap` `irot` `imir`, thumbnails, sequence tracks |
| HEVC | Main, Main 10, Main Still Picture, P and B frames, Range Extensions to 16 bits with extended precision, 4:0:0 to 4:4:4, every view of MV-HEVC streams (`heifer-hevc-dec`) |
| AV1 | intra and inter frames, layered images, 8 to 12 bits, 4:0:0 to 4:4:4, every loop filter, film grain, quantizer matrices |
| Colour | BT.601, 709, 2020, full and limited range, matrix and LUT RGB, grey, CMYK and Lab ICC profiles to sRGB |
| HDR | Apple and ISO 21496-1 gain maps, PQ and HLG to linear light, or tone-mapped to sRGB or to an HDR display's headroom |
| Metadata | EXIF, XMP, ICC, IPTC, region annotations |
| Encoding | HEVC in 8 and 10 bits, AV1 in 8, 10 and 12 bits; 4:2:0 to lossless, sequences, alpha, gain maps, metadata |

**AVIF encoding** is not in the default features: enable `avif-encoder` (`heifer-av1-enc` crate).
dav1d decodes its files exactly as heifer does.

**WebP** is not in the default features either: enable `webp` to decode (`heifer-webp-dec` crate) and
`webp-encoder` to encode too (`heifer-webp-enc` crate). `heifer::decode` and the other functions that
take a whole file then read it, and `EncodeCodec::WebP` writes it. `EncodeOptions::with_sharp_yuv` keeps
sharper edges between vivid colours in lossy files, and `with_near_lossless` makes lossless ones smaller
with pixels that differ a little. The EXIF orientation is left to the caller, as libwebp does. heifer-js does not read WebP.

**TIFF** works the same way: `tiff` decodes (`heifer-tiff` crate), and `tiff-encoder` adds
`EncodeCodec::Tiff`, which is lossless on 8 or 16 bits. `heifer::decode_all` gives every page. For
regions, files larger than the memory, floating-point samples and other compressions, use
`heifer-tiff` itself. heifer-js does not read TIFF.

**PNG** too: `png` decodes (`heifer-png` crate), animations included, and `png-encoder` adds
`EncodeCodec::Png`, which is lossless on 8 or 16 bits. heifer-js does not read PNG.

**Out of scope:**
- **H.264-in-HEIF (`avci`)** and **VVC (`vvc1`)**
- **Live / real-time video streaming** (Heifer targets still images and HEIF/AVIF image sequences)

See [compatibility and migration notes](docs/COMPATIBILITY.md) for the differences from `libheif`,
and [resource-limit guidance](docs/RESOURCE_LIMITS.md) for services decoding untrusted uploads.

## Conformance

CI runs these checks, and fails if a file is missing.

| Check | Result |
|---|---|
| HEVC version 1 streams identical to their reference MD5, every picture | 147 / 147 |
| HEVC Range Extensions streams, same check | 49 / 49 |
| MV-HEVC streams, same check on every view | 9 / 9 |
| AV1 items of the av1-avif test set identical to dav1d | 210 / 210 |
| Files of the same set identical to dav1d after RGB conversion | 172 / 172 |

Fifteen fuzz targets run continuously on CI (**11,605+ hours** accumulated so far). Corrupted and
truncated files return errors, never panics; `DecodeControl::with_damaged_tiles` keeps the tiles
that are left of a photo.

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,269 | 25 | 1,294 |
| `hevc` | 1,062 | 0 | 1,062 |
| `decode` | 1,001 | 0 | 1,001 |
| `container` | 998 | 0 | 998 |
| `cabac` | 992 | 0 | 992 |
| `parallel` | 991 | 0 | 991 |
| `preview` | 871 | 21 | 892 |
| `gain_map` | 850 | 21 | 871 |
| `encode` | 869 | 0 | 869 |
| `info` | 779 | 20 | 798 |
| `image_decoder` | 778 | 16 | 794 |
| `av1_encode` | 787 | 0 | 787 |
| `webp` | 151 | 0 | 151 |
| `webp_encode` | 96 | 0 | 96 |
| `tiff` | 82 | 0 | 82 |
| `png` | 29 | 0 | 29 |
| **Total** | **11,605** | **104** | **11,709** |
<!-- fuzz-hours:end -->

## Used by

- **[xberg](https://github.com/xberg-io/xberg)** (9,701 ★) — document-intelligence engine, where heifer replaced `libheif` on Linux, macOS, Windows, WebAssembly, Android and iOS ([PR #3649](https://github.com/xberg-io/xberg/pull/3649)).
- **[gridfinity-layout-tool](https://github.com/andymai/gridfinity-layout-tool)** (663 ★) — Gridfinity 3D drawer layout web app (compiled to WebAssembly for in-browser HEIC decoding).
- **[kiorg](https://github.com/houqp/kiorg)** (464 ★) — hacker's file manager with VIM-inspired keybindings.
- **[stella](https://github.com/stella/stella)** (298 ★) — open-source legal workspace (`packages/heic-decoder`).
- **[olo](https://github.com/benmyles/olo)** (281 ★) — BeOS-inspired native Rust desktop for Linux (Wayland).
- **[docling.rs](https://github.com/docling-project/docling.rs)** (187 ★) — shipped in production since v2.90.0 for pure-Rust HEIC/HEIF/AVIF decoding.
- **[tako](https://github.com/tako-sh/tako)** (81 ★) — build, run, and manage app instances anywhere.
- **[infumap](https://github.com/infumap/infumap)** (31 ★) — Rust desktop environment (`default-features = false` decode-only).
- **[choreographr](https://github.com/choreographr/choreographr)** (9 ★) — Rust AI agent system (`choreo-image`).
- **[graineo](https://github.com/graineo/graineo)** (5 ★) — open-source photo library and RAW developer.
- **[shadowroom](https://github.com/aaditagrawal/shadowroom)** (2 ★) — native photo culling app for Linux and macOS.
- **[markitai](https://github.com/Ynewtime/markitai)** (2 ★) — Markdown document converter (`markitai-core`).

## Performance

Decode time of heifer 1.10.0 on a 10-core Apple M5, against ffmpeg on the same file.

| Image | heifer | 1 thread | ffmpeg |
|---|---|---|---|
| Xiaomi, 5 MP | 10 ms | 49 ms | 11 ms |
| iPhone 13 Pro, 12 MP | 14 ms | 84 ms | 21 ms |
| 8000 × 6000, 48 MP | 75 ms | 0.43 s | 97 ms |
| Galaxy S24 Ultra, 200 MP | 0.15 s | 0.85 s | fails |

Full comparisons with libheif, heic-rs, heic, still265, x265 and Apple are in
[docs/BENCHMARKS.md](docs/BENCHMARKS.md).

| | `heifer` (`1.10.0`) | `libheif-rs` (C/C++) | `heic-rs` (`0.2.0`) | `heic` (`0.2.1`) |
|---|---|---|---|---|
| Safety & toolchain | 100 % safe Rust, WASM | C/C++ FFI, no WASM | Pure Rust | Pure Rust |
| License | MIT OR Apache-2.0 | LGPL-3.0 / GPL-2.0+ | MIT OR Apache-2.0 | AGPL-3.0 |
| Scope | HEIC + AVIF dec/enc + `.heics`/`.avis` + `unci` | HEIC + AVIF / VVC / AVC | HEIC dec, 8-bit still enc | HEIC decode |
| 12 MP iPhone photo, in memory (1t / 10t) | **74 ms / 13 ms** (`decode_rgba8`) | not measured | 118 ms / 20 ms | 123 ms / 120 ms |
| 12 MP iPhone photo to PNG, whole command | **88 ms** | 377 ms (`heif-convert`) | – | – |
| Colours vs Apple (median / worst) | **50.2 / 49.3 dB** | 47.4–50.3 dB | 48.1 / 39.7 dB (`0.1.5`) | 47.0 / 32.6 dB |
| HDR gain maps (Apple + ISO) | ✓ (decode + encode) | ✓ | – | extraction only |

## Crates

```text
heifer-cli           the heifer command
heifer               decode, encode, read_info, read_metadata, image integration
├── heifer-core      Image and DecodeControl, shared by the codecs
├── heifer-isobmff   HEIF and AVIF containers
├── heifer-hevc-dec  HEVC decoder
├── heifer-hevc-enc  HEVC encoder
├── heifer-av1-dec   AV1 decoder
├── heifer-av1-enc   AV1 encoder (AVIF)
├── heifer-webp-dec  WebP decoder
├── heifer-webp-enc  WebP encoder
├── heifer-tiff      TIFF decoder and encoder
├── heifer-png       PNG and APNG decoder and encoder
└── heifer-deflate   Deflate and zlib, for PNG and TIFF
```

## Stability & MSRV

- **SemVer**: strict semantic versioning verified in CI with
  [`cargo-semver-checks`](https://github.com/obi1kenobi/cargo-semver-checks); extensible public
  structs and enums (`Image`, `Options`, `PreviewOptions`, `EncodeOptions`, `ImageInfo`, `Metadata`,
  `GainMap`, `Error`, `ReadError`, and subcrate `Error` enums) are `#[non_exhaustive]` so new
  fields and variants do not break callers. Items hidden from the documentation are internal and
  may change in any release.
- **`image` crate**: the `image` feature uses `image` 0.25 throughout heifer 1.x. A later,
  incompatible version of `image` would get its own feature.
- **MSRV**: Rust **1.88** (`rust-version = "1.88"`), verified in CI for both `--all-features` and
  decode-only (`--no-default-features`, `--no-default-features --features image`) builds. Raising
  the MSRV post-1.0 will be documented in [CHANGELOG.md](CHANGELOG.md) and reserved for minor
  releases.

## Development

Every command used day to day is in [COMMANDS.md](COMMANDS.md).

```sh
./scripts/fetch-fixtures.sh
cargo test --workspace --all-features
```

<details>
<summary>Conformance, fuzzing, demo and releases</summary>

```sh
./scripts/fetch-conformance.sh                                # about 195 MB from itu.int
cargo test --release -p heifer-hevc-dec --test conformance    # reference MD5s
cargo build --release -p heifer-hevc-dec --example decode
./scripts/conformance.py                                      # comparison with ffmpeg

./scripts/fetch-corpus.sh                                     # about 240 MB of odd and ordinary files
cargo test --release -p heifer -p heifer-hevc-enc --all-features --test corpus

./scripts/fetch-fuzz-corpus.sh                                # nightly and cargo-fuzz
./scripts/fuzz.sh 8h

./scripts/build-demo.sh && python3 -m http.server -d demo/web 8000

git tag -a v0.9.0 -m "0.9.0 — what changed" && git push origin v0.9.0
```

The tag starts the `Release` workflow, which creates the GitHub release from the changelog and
publishes the crates to crates.io.

</details>

Contributions are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md) and [CHANGELOG.md](CHANGELOG.md).

## License

MIT or Apache-2.0, at your option.

HEVC is covered by patents. Heifer is an independent implementation for research and
interoperability; users are responsible for patent licensing where they live.

Validation relies on the ITU-T HEVC conformance bitstreams, the AOMedia av1-avif test files, the
test files of [pillow-heif](https://github.com/bigcat88/pillow_heif) and
[Nokia](https://github.com/nokiatech/heif), the fuzzing corpus of
[libheif](https://github.com/strukturag/libheif), and [ffmpeg](https://ffmpeg.org) and
[dav1d](https://code.videolan.org/videolan/dav1d) as reference decoders.
