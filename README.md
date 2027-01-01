<div align="center">

<img src="docs/images/logo-rounded.png" alt="heifer" width="240">

<h1>HEIC, HEIF and AVIF for Rust and JavaScript</h1>

**Heifer reads and writes HEIC, HEIF and AVIF images in pure, safe Rust.**<br>
For Rust, JavaScript, the browser and the command line. No C, no `libheif`, no `unsafe`.

[![crates.io](https://img.shields.io/crates/v/heifer?label=crates.io)](https://crates.io/crates/heifer)
[![npm](https://img.shields.io/npm/v/heifer-js?label=npm)](https://www.npmjs.com/package/heifer-js)
[![docs.rs](https://img.shields.io/docsrs/heifer?label=docs.rs)](https://docs.rs/heifer)
[![CI](https://img.shields.io/github/actions/workflow/status/memsafe-codecs/Heifer/ci.yml?branch=main&label=CI)](https://github.com/memsafe-codecs/Heifer/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-blue)](#license)

[Try it in your browser](https://memsafe-codecs.github.io/Heifer/) · [Documentation](https://docs.rs/heifer) · [Benchmarks](docs/BENCHMARKS.md) · [Changelog](CHANGELOG.md)

<picture><source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/memsafe-codecs/Heifer/main/docs/images/chart-read-heic-dark.svg"><img src="docs/images/chart-read-heic-light.svg" width="380" alt="Reading a 12 MP iPhone photo, all cores: heifer 13 ms, heic-rs 30 ms, libheif 62 ms"></picture>
<picture><source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/memsafe-codecs/Heifer/main/docs/images/chart-size-heic-dark.svg"><img src="docs/images/chart-size-heic-light.svg" width="380" alt="Size of HEIC files at the same quality: heifer 100, x265 medium 110, heic-rs 170"></picture>
<picture><source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/memsafe-codecs/Heifer/main/docs/images/chart-read-js-dark.svg"><img src="docs/images/chart-read-js-light.svg" width="380" alt="Reading a 12 MP HEIC photo in Node.js: heifer-js 117 ms, heic-decode 192 ms, libheif-js 353 ms"></picture>
<picture><source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/memsafe-codecs/Heifer/main/docs/images/chart-read-avif-dark.svg"><img src="docs/images/chart-read-avif-light.svg" width="380" alt="Time to read 3,412 AVIF pictures, all cores: heifer 100, dav1d 125"></picture>

</div>

## Pick what you need

| You want to | Use | Get it |
|---|---|---|
| Read or write HEIC and AVIF in Rust | `heifer` | `cargo add heifer` |
| Open HEIC photos with the `image` crate | `heifer` with the `image` feature | `cargo add heifer --features image` |
| Read iPhone photos in a web page or in Node.js | `heifer-js` | `npm install heifer-js` |
| Replace `heic2any`, `heic-to` or `heic-decode` | `heifer-js`, same functions | [change one import](npm/README.md) |
| Replace `libheif-rs` | `heifer` | [migration guide](docs/MIGRATION.md) |
| Convert files in a terminal | `heifer-cli` | `cargo install heifer-cli` |
| Convert a photo now, with nothing to install | the demo, which keeps files on your device | [open it](https://memsafe-codecs.github.io/Heifer/) |

## Why heifer

HEIC is the default photo format of iPhones and of many Android phones. Reading it has mostly meant
`libheif`: a C++ library, its codecs, and a toolchain to build them on every system. Heifer is an
independent implementation of HEIF, HEVC and AV1 in Rust. It has no system library to install and
builds wherever Rust builds: macOS, Windows, Linux with glibc or musl, ARM, and WebAssembly.

It handles the photos people really have: iPhone grids, 200-megapixel Samsung files, Xiaomi and Sony
cameras, rotation, transparency, 10-bit colours, bursts, depth maps and HDR gain maps. Colours are
converted to sRGB from the profile of the file, so Display P3 photos of iPhones look right. EXIF, XMP,
ICC and IPTC data are read and kept, and the GPS position can be removed without touching the pixels.

It is also a full encoder. HEIC and AVIF files are written lossy or lossless, with transparency,
metadata and animations, at five speed settings.

It is made for files you do not trust, such as uploads: there is no `unsafe` code, damaged files return
an error, and you set the limits on size, memory and threads. The licence is MIT or Apache-2.0, with no
copyleft, for open-source and commercial products alike.

## Performance

| Codec | In short | Details |
|---|---|---|
| HEVC decoder (HEIC) | faster on average than 13 other decoders, ffmpeg included, on Apple, AMD and Intel processors¹ | [heatmap and method](docs/HEVC_DECODER.md) |
| HEVC encoder (HEIC) | files 8% smaller than those of x265 `medium`, in less time | [against x265 and heic-rs](docs/BENCHMARKS.md#heic-encoding-in-1100) |
| AV1 decoder (AVIF) | 20% less time than dav1d on all cores of an Apple M5; behind dav1d on one thread of x86-64 | [against dav1d](docs/BENCHMARKS.md#still-avif-decoding) |
| AV1 encoder (AVIF) | files 7% smaller than those of `avifenc -s 6` | [against aom and SVT-AV1](docs/BENCHMARKS.md#still-avif-encoding-photopng) |
| WebP | faster than `dwebp`, smaller files than `cwebp` at equal quality | [against libwebp](docs/BENCHMARKS.md#webp) |
| JavaScript | 1.6 times faster than `heic-decode` | [in Node.js](docs/BENCHMARKS.md#in-javascript) |

¹ Since 1.12.0. The figures below are those of heifer 1.11.0 on an Apple M5, December 2026. Lower is better.

**Reading**

| | heifer | Others |
|---|---:|---|
| iPhone photo, 12 MP, all cores | **13 ms** | heic-rs 30 ms, libheif 62 ms |
| iPhone photo, 12 MP, 1 thread | **78 ms** | heic-rs 133 ms, libheif 237 ms |
| Samsung photo, 200 MP, all cores | **134 ms** | |
| iPhone photo to PNG, whole command | **86 ms** | libheif 382 ms |
| 12 MP photo in JavaScript, 1 thread | **117 ms** | heic-decode 192 ms, libheif-js 353 ms |
| 3,412 AVIF pictures of the web, all cores | **20% less time** | than dav1d |

**Writing**, at equal quality (SSIM) on 66 test pictures

| | Size of the files | Speed |
|---|---|---|
| HEIC, default speed, against x265 `medium` | **9% smaller**, 4% on photos | more than 1.4 times faster on average |
| HEIC, `Fastest`, against heic-rs | **21% smaller** | twice as fast |
| AVIF, default speed, against `avifenc -s 6` (aom) | **7% smaller**, 4% on photos | |

On Linux and Windows PCs (x86-64, 4 threads), iPhone photos are read 1.6 to 1.8 times faster than with
libheif, and about 1.6 times faster than with heic-rs.

Method, other processors, more formats and more rivals: [benchmarks](docs/BENCHMARKS.md).

## Compared with other libraries

| | heifer | [libheif](https://github.com/strukturag/libheif) | [`heic-rs`](https://crates.io/crates/heic-rs) | [`heic`](https://crates.io/crates/heic) | [`rav1d-safe`](https://crates.io/crates/rav1d-safe) |
|---|---|---|---|---|---|
| Licence | **MIT or Apache-2.0** | LGPL-3.0 | MIT or Apache-2.0 | AGPL-3.0 or commercial | AGPL-3.0 or commercial |
| Language | Rust, no `unsafe` | C++, with C and C++ codecs | Rust, no `unsafe` | Rust, no `unsafe` | Rust, no `unsafe` in the main crate |
| Reads HEIC | ✅ | ✅ | ✅ | ✅ | – |
| Writes HEIC | ✅ | ✅ with x265 | ✅ 8-bit photos | – | – |
| Reads AVIF | ✅ | ✅ with dav1d or aom | – | ✅ with `rav1d-safe` | AV1 only |
| Writes AVIF | ✅ | ✅ with aom, rav1e or SVT-AV1 | – | – | – |
| Animations and bursts | ✅ read and write | ✅ read and write | – | first image | AV1 only |
| HDR gain maps | ✅ read, apply, write | ✅ | – | ✅ read | – |

The other columns come from the documentation of each project, as of December 2026.

## Formats

| Format | Read | Write | Rust feature | In `heifer-cli` | In `heifer-js` |
|---|:---:|:---:|---|:---:|:---:|
| HEIC, HEIF | ✅ | ✅ | on by default | ✅ | read |
| `.heics` sequences | ✅ | ✅ | on by default | ✅ | main image |
| AVIF, `.avis` | ✅ | ✅ | reading by default, `avif-encoder` to write | ✅ | write |
| WebP | ✅ | ✅ | `webp`, `webp-encoder` | ✅ | – |
| TIFF, BigTIFF | ✅ | ✅ | `tiff`, `tiff-encoder` | ✅ | – |
| PNG, APNG | ✅ | ✅ | `png`, `png-encoder` | ✅ | – |

In the Rust library, every codec is heifer's own. Profiles, bit depths, colour spaces and metadata in detail:
[compatibility](docs/COMPATIBILITY.md#what-is-supported).

## Examples

### Rust

```toml
[dependencies]
heifer = "1"
# Reading only, a smaller build:
# heifer = { version = "1", default-features = false, features = ["heic", "avif"] }
```

```rust
let bytes = std::fs::read("photo.heic")?;

// HEIC or AVIF to pixels, upright
let image = heifer::decode(&bytes)?;
let rgba: Vec<u8> = image.to_rgba8();

let srgb = heifer::decode_srgb(&bytes)?;    // colours converted to sRGB
let hdr = heifer::decode_hdr(&bytes)?;      // linear light, gain map applied
let info = heifer::read_info(&bytes)?;      // size, bit depth, alpha, without decoding
let meta = heifer::read_metadata(&bytes)?;  // EXIF, XMP, IPTC, ICC

// Pixels to HEIC
let options = heifer::EncodeOptions::new().with_quality(80);
let heic = heifer::encode_rgba8(width, height, &rgba, &options)?;
```

With the `image` crate:

```rust
heifer::image_crate::register_image_decoder_hooks();
let img = image::open("photo.heic")?;

// RGB pixels of 8 or 16 bits to HEIC or AVIF, with ICC and EXIF, without copying the image
let mut heic = Vec::new();
let mut encoder = heifer::image_crate::HeifEncoder::with_options(&mut heic, options);
encoder.set_icc_profile(icc)?;    // these methods are those of `image::ImageEncoder`
encoder.set_exif_metadata(exif)?;
encoder.write_image(&rgb, width, height, image::ExtendedColorType::Rgb8)?;
```

Photos sent by strangers, with limits:

```rust
let options = heifer::Options::new().with_max_threads(1).with_max_pixels(50_000_000);
let image = heifer::decode_with_options(&bytes, &options)?;
```

### JavaScript

```js
import { decode } from "heifer-js";

const { width, height, data } = await decode(await file.arrayBuffer()); // sRGB RGBA
canvas.width = width;
canvas.height = height;
canvas.getContext("2d").putImageData(new ImageData(data, width, height), 0, 0);
```

Previews, regions, metadata and AVIF encoding: [heifer-js](npm/README.md).

### Command line

```sh
heifer IMG_1234.heic photo.jpg           # convert
heifer photos --to jpg -o converted      # a whole folder
heifer photo.png photo.heic -q 80        # to HEIC
heifer photo.png photo.avif              # to AVIF
heifer info IMG_1234.heic                # size, camera, metadata (--json for scripts)
```

Without Rust, take a binary from the [latest release](https://github.com/memsafe-codecs/Heifer/releases/latest).
All the options: [heifer-cli](crates/heifer-cli/README.md).

## Conformance and robustness

CI compares every picture with the reference, and fails if a file is missing.

| Check | Identical |
|---|---:|
| Official HEVC streams: version 1, Range Extensions, MV-HEVC, Screen Content Coding | 220 / 220 |
| AV1 items of the av1-avif test set, against dav1d | 210 / 210 |
| Files of the same set after conversion to RGB, against dav1d | 172 / 172 |

- **Fuzzing.** Sixteen targets run continuously on CI: [**13,246+ hours** accumulated so far](docs/FUZZING.md).
- **Damaged files** return an `Error`, never a panic. `DecodeControl::with_damaged_tiles` keeps the parts
  of a photo that can still be read.
- **Limits** for services that receive files: [resource limits](docs/RESOURCE_LIMITS.md).

## Used by

| Project | What it does with heifer |
|---|---|
| [xberg](https://github.com/xberg-io/xberg) (9.7k ★) | document engine; heifer replaced `libheif` on Linux, macOS, Windows, WebAssembly, Android and iOS ([PR #3649](https://github.com/xberg-io/xberg/pull/3649)) |
| [gridfinity-layout-tool](https://github.com/andymai/gridfinity-layout-tool) (707 ★) | reads HEIC photos in the browser, through WebAssembly |
| [kiorg](https://github.com/houqp/kiorg) (467 ★) | file manager |
| [olo](https://github.com/benmyles/olo) (311 ★) | Linux desktop |
| [stella](https://github.com/stella/stella) (301 ★) | legal workspace |
| [docling.rs](https://github.com/docling-project/docling.rs) (201 ★) | document conversion, HEIC and AVIF since v2.90.0 |

Also in [tako](https://github.com/tako-sh/tako), [infumap](https://github.com/infumap/infumap),
[choreographr](https://github.com/choreographr/choreographr), [graineo](https://github.com/graineo/graineo),
[shadowroom](https://github.com/aaditagrawal/shadowroom) and [markitai](https://github.com/Ynewtime/markitai).

## Documentation

| | |
|---|---|
| [API reference](https://docs.rs/heifer) | every function of the Rust library |
| [Migration from `libheif-rs`](docs/MIGRATION.md) | each call and its equivalent |
| [WebAssembly](docs/WASM.md) | your own build for the browser |
| [Compatibility](docs/COMPATIBILITY.md) | what is supported, and the differences from `libheif` |
| [Resource limits](docs/RESOURCE_LIMITS.md) | memory, size and threads on a server |
| [Benchmarks](docs/BENCHMARKS.md) | figures and method |
| [HEVC decoder](docs/HEVC_DECODER.md) | speed against 13 other decoders, and what is checked |
| [Architecture](docs/ARCHITECTURE.md) | the crates and how they fit together |
| [Contributing](CONTRIBUTING.md) | tests, style and [commands](COMMANDS.md) |

## Stability

Heifer follows semantic versioning, checked on CI with
[`cargo-semver-checks`](https://github.com/obi1kenobi/cargo-semver-checks). Public structs and enums that
may grow are `#[non_exhaustive]`; items hidden from the documentation are internal and may change in any
release. The `image` feature uses `image` 0.25 throughout heifer 1.x. The minimum Rust version is
**1.88**: it is checked on CI, and only rises in minor releases, with a note in the
[changelog](CHANGELOG.md).

## License

MIT or Apache-2.0, at your option.

HEVC is covered by patents. Heifer is an independent implementation for research and
interoperability; users are responsible for patent licensing where they live.

Validation relies on the ITU-T HEVC conformance bitstreams, the AOMedia av1-avif test files, the
test files of [pillow-heif](https://github.com/bigcat88/pillow_heif) and
[Nokia](https://github.com/nokiatech/heif), the fuzzing corpus of
[libheif](https://github.com/strukturag/libheif), and [ffmpeg](https://ffmpeg.org) and
[dav1d](https://code.videolan.org/videolan/dav1d) as reference decoders.
