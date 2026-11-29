<div align="center">

<img src="docs/images/banner.webp" alt="Heifer: HEIF/HEIC decoder and encoder in pure Rust" width="100%">

<h1>Heifer — Pure-Rust HEIC/HEIF Decoder &amp; Encoder</h1>

**Pure-Rust HEIC/HEIF, AVIF & `.heics` decoder & encoder.**<br>
`#![forbid(unsafe_code)]` · zero C/`libheif`/`dav1d` dependency · WASM-ready · `image` crate support.

[![crates.io](https://img.shields.io/crates/v/heifer.svg)](https://crates.io/crates/heifer)
[![docs.rs](https://img.shields.io/docsrs/heifer)](https://docs.rs/heifer)
[![CI](https://github.com/HarpeLm/Heifer/actions/workflows/ci.yml/badge.svg)](https://github.com/HarpeLm/Heifer/actions/workflows/ci.yml)
[![Fuzz](https://github.com/HarpeLm/Heifer/actions/workflows/fuzz.yml/badge.svg)](https://github.com/HarpeLm/Heifer/actions/workflows/fuzz.yml)
[![Fuzz Hours](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/HarpeLm/Heifer/main/docs/fuzz-stats.json)](https://github.com/HarpeLm/Heifer/actions/workflows/fuzz.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

**[▶ Try it in your browser](https://harpelm.github.io/Heifer/)** — drop a `.heic` photo or `.heics` image sequence to view or play it, or convert PNG/JPEG/GIF/APNG to HEIC/HEICS; everything runs locally in heifer compiled to WebAssembly.


<table>
  <tr>
    <td align="center" width="25%"><h2>62 / 62</h2><sub>HEVC conformance streams<br>identical to ffmpeg</sub></td>
    <td align="center" width="25%"><h2>0</h2><sub>lines of <code>unsafe</code><br>or C code</sub></td>
    <td align="center" width="25%"><h2>200 MP</h2><sub>Galaxy S24 Ultra photos<br>decoded in 0.19 s</sub></td>
    <td align="center" width="25%"><h2>≈ 250 KB</h2><sub>WebAssembly build<br>for the browser</sub></td>
  </tr>
</table>

</div>

<br>

## <img src="docs/icons/problem.svg" width="24" height="24" align="top"> Why Heifer?

HEIC is the default photo format on iPhones and many Android phones, yet reading and writing it from
Rust has mostly meant leaning on C and C++.

<table width="100%">
  <tr>
    <td width="33%" valign="top">
      <h3 align="center"><img src="docs/icons/chain.svg" width="20" height="20" align="top"> C dependencies</h3>
      <p align="center">Existing crates bind to libheif and libde265: a system toolchain, painful cross-compilation and static linking.</p>
    </td>
    <td width="33%" valign="top">
      <h3 align="center"><img src="docs/icons/globe-off.svg" width="20" height="20" align="top"> No browser</h3>
      <p align="center">C bindings do not compile to <code>wasm32-unknown-unknown</code>, so HEIC photos cannot be decoded client-side.</p>
    </td>
    <td width="33%" valign="top">
      <h3 align="center"><img src="docs/icons/unlock.svg" width="20" height="20" align="top"> Untrusted input</h3>
      <p align="center">Image files come from anywhere. A video-codec-sized C parser is a large attack surface for a photo upload.</p>
    </td>
  </tr>
</table>

**Heifer** is an independent implementation of HEIF and HEVC written entirely in safe Rust, validated
against the official conformance bitstreams. Add one line to `Cargo.toml` and it builds anywhere Rust
builds (Linux, macOS, Windows and WebAssembly are tested in CI), with no system library to install.

Coming from [`libheif-rs`](https://crates.io/crates/libheif-rs)? A call-by-call guide maps the two
APIs and fills in the diffs: **[docs/MIGRATION.md](docs/MIGRATION.md)**.

## <img src="docs/icons/solution.svg" width="24" height="24" align="top"> Features

- **Correct**: identical to ffmpeg on 62/62 comparable HEVC conformance bitstreams; 42 also verified against the reference decoder's MD5 hashes. Image sequences (P and B frames): every picture of 114 conformance bitstreams matches its MD5.
- **Real photos**: iPhone (48-tile grids, rotation, spatial photos), Samsung 200 MP, Xiaomi, Sony.
- **Safe**: `#![forbid(unsafe_code)]`, size limits against malicious files, fuzzed continuously on CI.
- **Complete**: alpha, overlays, crop/rotation/mirror, 8–12 bit, EXIF/XMP/ICC metadata, colour
  management to sRGB (`decode_srgb`, from the ICC profile, `nclx`, or the HEVC VUI).
- **Encoder**: writes HEIC photos and `.heics` sequences (P, B and hierarchical B-frames, TMVP, `auxl` alpha tracks) from RGB(A) pixels, in parallel tiles like iPhone photos, in 4:2:0, 4:2:2, 4:4:4 or lossless, 8 or 10 bits, with `EncodeSpeed` presets; checked with Apple's ImageIO and ffmpeg.
- **AVIF**: pure-Rust AV1 image decoding (`heifer-av1-dec`, behind the default `avif` feature): 8/10/12-bit, 4:2:0 / 4:2:2 / 4:4:4 / monochrome, multi-threaded grid tiles, bounded previews, `clap`/`irot`/`imir` transforms, and `dav1d`-verified pixels.
- **Portable**: optional [`image`](https://crates.io/crates/image) integration, and it compiles to WebAssembly (≈ 250 KB).

## <img src="docs/icons/code.svg" width="24" height="24" align="top"> Quick start

**Command line**: convert photos without installing libheif or ffmpeg.

```sh
cargo install heifer-cli
heifer IMG_1234.heic photo.jpg                      # or: heifer *.HEIC --to jpg -o converted
heifer photo.png photo.heic -q 80                   # to HEIC, 4:2:0
heifer art.png art.heic --format 444                # full-resolution chroma (or 422: half width)
heifer photo.png photo.heic -s 500K                 # the best quality that fits in 500 KB
heifer shot.png shot.heic --lossless                # no quantization (8-bit input)
heifer frames/*.png burst.heics --fps 24 --b-frames 3   # image sequence with B-frames
heifer animation.gif animation.heics --speed fast   # GIF/APNG/HEIF sequence to .heics
heifer IMG_1234.heic photo.png --depth              # extract the Portrait depth map too
heifer info IMG_1234.heic                           # size, tiles, camera, auxiliary images, metadata
```

**Library**:

```toml
[dependencies]
heifer = "0.9"
```

Decoding only? Turn off the default `encoder` feature (or use `default-features = false` for minimal HEVC/ISOBMFF decoding):

```toml
[dependencies]
heifer = { version = "0.9", default-features = false }
```

**Drop-in `image` crate hook (5 lines, copy-paste ready)**:

```toml
[dependencies]
heifer = { version = "0.9", features = ["image"] }
image  = "0.25"
```

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    heifer::image_crate::register_image_decoder_hooks();
    let img = image::open("photo.heic")?; // .heic / .heif / .hif + magic-byte detection
    img.save("photo.png")?;
    Ok(())
}
```

Or try the examples on your own photos:

```sh
cargo run --release -p heifer --example heic2png -- photo.heic photo.png
cargo run --release -p heifer --example to_heic -- photo.png photo.heic 80
cargo run --release -p heifer --example metadata -- photo.heic
```

## <img src="docs/icons/code.svg" width="24" height="24" align="top"> Decode a HEIC

```rust
let bytes = std::fs::read("photo.heic")?;
let image = heifer::decode(&bytes)?;    // primary image, with alpha, crop/rotation/mirror applied

println!("{}×{}, {}-bit, alpha: {}", image.width, image.height, image.bit_depth, image.has_alpha);
let rgba: Vec<u8> = image.to_rgba8();   // or to_rgb8(); image.data keeps 16-bit samples

let preview = heifer::decode_thumbnail(&bytes)?;   // the embedded thumbnail, if any: much faster

// From a file or any `Read + Seek`, without holding the whole file: only the boxes and the item
// data the image needs are read (thumbnails and other images are skipped).
let image = heifer::decode_reader(std::io::BufReader::new(std::fs::File::open("photo.heic")?))?;

// Auxiliary images next to the primary one: depth maps of Portrait photos, alpha planes, ...
for aux in heifer::auxiliary_images(&bytes)? {
    println!("{}: {}×{}, {} bits, depth: {}", aux.urn, aux.width, aux.height, aux.bit_depth, aux.is_depth());
}
let depth = heifer::decode_auxiliary_urn(&bytes, heifer::DEPTH_URN)?;
```

The code values of `decode` are those of the file's own colour space: most iPhone and many camera
photos are `Display P3` (tagged with an ICC profile) and would look washed out if shown as sRGB.
`decode_srgb` converts them, from the ICC profile when there is one, else `nclx`, else the
colour primaries and transfer declared by the HEVC VUI:

```rust
let srgb = heifer::decode_srgb(&bytes)?;                               // ICC / nclx applied, in sRGB
let small = heifer::decode_srgb_rgba8(&bytes, &Default::default())?;   // 8-bit, half the memory
```

Files in a colour space heifer cannot convert (an ICC profile whose input space is not RGB) are
refused with `Error::Unsupported`. PQ and HLG files are HDR: `decode_srgb` refuses them, and
`decode_hdr` returns them in linear light (see the HDR section below).

Limit threads and image size, for example on a server that accepts uploads:

```rust
let options = heifer::Options::new()
    .with_max_threads(1)         // 0 = all cores (default); grid tiles are decoded in parallel
    .with_max_pixels(50_000_000); // reject larger images (default: 2^28 pixels)
let image = heifer::decode_with_options(&bytes, &options)?;
```

## <img src="docs/icons/code.svg" width="24" height="24" align="top"> Encode a HEIC

```rust
let options = heifer::EncodeOptions::new().with_quality(80);                  // 0..=100
let heic: Vec<u8> = heifer::encode_rgba8(width, height, &rgba, &options)?;    // or encode_rgb8
std::fs::write("photo.heic", heic)?;

let again = heifer::encode(&heifer::decode(&bytes)?, &options)?;              // re-encode an Image

// Keep EXIF, XMP and the ICC profile of the original:
let meta = heifer::read_metadata(&bytes)?;
let smaller = heifer::encode_with_metadata(&heifer::decode(&bytes)?, &meta, &options)?;

// Full-resolution chroma, for graphics and text, or exact pixels:
let sharp = heifer::encode_rgba8_with_format(
    width, height, &rgba, heifer::EncodeFormat::Ycbcr444, &options)?;
let exact = heifer::encode_rgba8_with_format(
    width, height, &rgba, heifer::EncodeFormat::Lossless, &options)?;
```

`EncodeFormat` also selects the format when re-encoding an `Image`:
`encode_with_format`, `encode_with_metadata_and_format`, `encode_rgb8_with_format` and
`encode_rgba8_with_format`. They are additive: `encode`, `encode_rgb8` and `encode_rgba8` keep
their signatures and write 4:2:0. Image sequences (`.heics`) use `encode_sequence`,
`encode_sequence_with_format`, `encode_sequence_to_size` and
`encode_sequence_to_size_with_format`, with `EncodeSpeed` (`Fast`, `Medium`, `Slow`), configurable
`keyframe_interval` / `b_frames` (including hierarchical B-frames, TMVP, `ctts` v0 + `edts`/`elst`),
and automatic alpha auxiliary tracks (`auxl`/`auxi`) for transparent frames.

`Ycbcr444` codes chroma at full resolution in a Range Extensions (profile 4) stream (`Ycbcr422`
halves chroma width only). `Lossless` codes GBR 4:4:4 with `matrix_coeffs = 0` and no transform or
quantization, so decoding returns the input samples exactly, alpha included; the files are
considerably larger. 4:2:2 and 4:4:4 streams are decoded by Apple's ImageIO and by ffmpeg.

When the metadata carries an ICC profile, it is attached to every image item (tiles, grid and
thumbnail) and no `nclx` colour box is written, as in iPhone photos: the profile is the file's
colour space. Without one, files are tagged sRGB with `nclx`.

By default images are stored as YCbCr 4:2:0 (sRGB, BT.601 full range), in 10 bits (HEVC Main 10)
when the image has more than 8 bits per sample (e.g. 16-bit PNGs), which keeps gradients free of
banding, and split into 512×512 tiles that are encoded in parallel, like iPhone photos;
transparency is kept as an alpha plane. A 12 MP image takes about 0.69 s on 10 cores. At quality
80, a re-encoded Apple photo has a PSNR of 42.0 dB against the original, both decoded by Apple
(1.0 bit per pixel).

The files are decoded by Apple's ImageIO (used by Preview and `sips`) and by ffmpeg. The encoder
chooses block sizes (64×64 down to 4×4), transform splits and prediction modes by rate-distortion
cost, with RDOQ, sign data hiding, transform skip and SAO. At equal quality its files are 4.9%
smaller than those of x265's `medium` preset and 2.7% smaller than `slow` (PSNR, 6:1:1), and
within 0.1–0.5% of still265's Slow preset ([benchmarks](docs/BENCHMARKS.md)).

## <img src="docs/icons/code.svg" width="24" height="24" align="top"> Inspect containers and metadata

Read post-transform dimensions, bit depth, alpha presence and EXIF/XMP/IPTC/ICC without decoding
pixels:

```rust
let info = heifer::read_info(&bytes)?;
println!("{}×{}, {}-bit, alpha: {}, kind: {}",
    info.width, info.height, info.bit_depth, info.has_alpha, info.kind.as_str());

let meta = heifer::read_metadata(&bytes)?;
if let Some(exif) = meta.exif_fields() {
    println!("{:?} {:?} taken {:?}", exif.make(), exif.model(), exif.date_time());
}
let icc: Option<Vec<u8>> = meta.icc_profile;   // also meta.exif (raw TIFF) and meta.xmp

// IPTC-IIM: caption, keywords, credit and location of news and stock photos.
if let Some(block) = heifer::read_iptc(&bytes)? {
    let iptc = heifer::Iptc::parse(&block)?;
    println!("{:?} {:?} {:?}", iptc.caption(), iptc.keywords(), iptc.city());
}

// Header-only reads from any `Read + Seek`: a few kilobytes of a large file.
let mut file = std::fs::File::open("photo.heic")?;
let info = heifer::read_info_reader(&mut file)?;
let meta = heifer::read_metadata_reader(&mut file)?;
```

## <img src="docs/icons/code.svg" width="24" height="24" align="top"> HDR photos

Recent iPhones store an HDR *gain map* next to the normal image. `decode_hdr` applies it and
returns linear-light RGB where 1.0 is SDR white and highlights go up to the photo's headroom,
matching Apple's own decoder (within 0.3% on average on an iPhone 12 Pro photo):

```rust
let hdr = heifer::decode_hdr(&bytes)?;          // f32 RGB, Display P3 primaries for iPhone photos
println!("headroom {:.2}×", hdr.headroom);      // e.g. 4.00: highlights up to 4× SDR white

// Or apply the gain map yourself, e.g. on the GPU:
if let Some(gain) = heifer::read_gain_map(&bytes)? {
    println!("{}×{} gain map, headroom {:.2}", gain.width, gain.height, gain.headroom);
}
```

`decode_hdr` also reads ISO 21496-1 gain maps stored as HEIF `tmap` items, including their
per-channel gain, gamma, offset, and headroom metadata. ISO gain maps take precedence when both
formats are present; `read_gain_map` exposes the legacy Apple map.

Files that carry a PQ (transfer 16) or HLG (18) signal instead are linearised on the same scale,
where 1.0 is the BT.2408 reference white of 203 cd/m²: PQ reaches about 49.3 at peak and HLG about
4.9. The transfer is read from `nclx`, or from the HEVC VUI when the file has no `colr` box.
`decode_hdr` applies no tone mapping, so a display pipeline that cannot show that range has to
map it down itself. `decode_srgb` refuses these files and points to `decode_hdr`.

The reverse direction writes the same standard form: a monochrome, half-resolution gain map in a
hidden item, referenced by a `tmap` metadata item, with the base and tone-mapped items grouped as
alternatives. macOS (ImageIO) reads the result back as HDR, and it is the form recent Samsung
phones write.

```rust
// `hdr.data` is linear light in the base image's primaries; `hdr.headroom` is the ratio of
// HDR white to SDR white (4.0: highlights reach four times SDR white).
let bytes = heifer::encode_hdr(&base, &hdr, &heifer::EncodeOptions::default())?;

// Or keep EXIF, XMP and the ICC profile of the base image:
let bytes = heifer::encode_hdr_with_metadata(&base, &hdr, &metadata, &options)?;
```

`encode_hdr` assumes that `base` is sRGB-encoded, as `encode` tags it, and that `hdr` uses the same
primaries. It does not convert between colour spaces, and clips values above `hdr.headroom`. The
gain map is coded at the same `quality` as the base image; the headroom itself is stored as the
ISO 21496-1 `log2` gain range, so any headroom above 1 works.

## <img src="docs/icons/code.svg" width="24" height="24" align="top"> `image` crate integration

```toml
heifer = { version = "0.8", features = ["image"] }
```

```rust
heifer::image_crate::register_image_decoder_hooks();
let img = image::open("photo.heic")?;   // .heic / .heif / .hif, plus content detection

let file = std::fs::File::create("photo.heic")?;
img.write_with_encoder(heifer::image_crate::HeifEncoder::new(file))?;   // write a HEIC
```

Applications that already decode several images in parallel can register the hooks with
`register_image_decoder_hooks_with_options(heifer::Options::new().with_max_threads(1))`.

`HeifDecoder` implements `image::ImageDecoder` (8- and 16-bit RGB/RGBA, EXIF/XMP/ICC) lazily: container
metadata, dimensions (including `image::image_dimensions`), and `ImageDecoder::set_limits` are
resolved from headers before decoding pixels, and 8-bit images decode directly without a 16-bit
intermediate buffer. The HEIF orientation is already applied, so it is never applied twice.

`HeifEncoder` implements `image::ImageEncoder`: 8- and 16-bit grey and RGB, with or without alpha,
and the ICC profile and EXIF set by `image`. (`image::save` only knows the formats built into
`image`, so writing goes through `write_with_encoder`.)

## <img src="docs/icons/layers.svg" width="24" height="24" align="top"> Supported formats / features

| | Supported | Not yet |
|---|---|---|
| **Container** | grids, overlays (`iovl`), alpha planes, auxiliary images (depth maps, gain maps, listed and decoded by ID or URN), uncompressed images (`unci`, ISO/IEC 23001-17) as primary and auxiliary images, `clap`/`irot`/`imir`, thumbnails, multiple images, all `iloc` construction methods, sequence tracks (`ctts` v0 + `edts`/`elst`, `auxl` alpha tracks) | — |
| **HEVC** | Main, Main 10, Main Still Picture, P and B frames (image sequences), intra Range Extensions: 8–12 bit and 16-bit, 4:0:0 / 4:2:0 / 4:2:2 / 4:4:4, tiles, WPP, PCM, scaling lists, deblocking, SAO | extended precision processing |
| **Colour** | YCbCr → RGB, BT.601 / 709 / 2020, full and limited range, primaries and transfer (`colr` nclx, else HEVC VUI); chroma upsampled like Apple's decoder (≈ 50 dB from Apple's output on Apple photos); matrix/TRC and LUT-based (`A2B0`/`A2B1`, `lut8`/`lut16`/`lutAtoB`) RGB ICC profiles (`Display P3`, `Adobe RGB`, camera LUT profiles, …) converted to sRGB by `decode_srgb` (matched to littleCMS) | ICC profiles whose input space is not RGB; `B2A` output tables / soft proofing |
| **HDR** | Apple gain maps and ISO 21496-1 `tmap` gain maps; PQ (transfer 16) and HLG (18) linearised by `decode_hdr` on the BT.2408 203 cd/m² scale, from `nclx` or the HEVC VUI; display-headroom limiting for gain maps | tone mapping PQ/HLG to a display |
| **Metadata** | EXIF (with a small reader for camera, date, orientation, GPS), XMP, ICC, IPTC-IIM (from an `iptc` item or EXIF; caption, keywords, by-line, copyright, place, date), region annotations (`rgan`: points, rectangles, ellipses, polygons, masks, with `udes` names and tags; read and written) | writing IPTC |
| **Encoding** | HEIC and `.heics` image sequences from 8- to 16-bit RGB(A): HEVC Main and Main 10, 4:2:0, 4:2:2, 4:4:4 and lossless (Range Extensions profile 4), P and hierarchical B-frames, TMVP, `EncodeSpeed` presets, alpha planes and `auxl` alpha tracks, 512×512 grid tiles, 320-pixel thumbnails, any size, EXIF/XMP/ICC; ISO 21496-1 HDR gain maps (`tmap`); HEIF writing (items, grids, alpha, thumbnails, metadata, `clap`, entity groups, sequence tracks) | — |

## <img src="docs/icons/shield.svg" width="24" height="24" align="top"> Conformance

The first picture of 66 official conformance bitstreams (ITU-T H.265.1) covering Main, Main 10 and
the Range Extensions:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/conformance-dark.svg">
  <img src="docs/images/conformance-light.svg" alt="HEVC conformance: 38 streams identical to ffmpeg and hash-verified, 24 identical to ffmpeg, 4 hash-verified that ffmpeg cannot decode" width="100%">
</picture>

| Check | Result |
|---|---|
| Identical to ffmpeg, sample for sample | **62 / 62** comparable streams |
| Verified against the reference decoder's picture hash (MD5 / checksum SEI) | **42** streams, including 4 that ffmpeg cannot decode |
| Not supported | **0** |

### Robustness

Eleven [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) targets with HEIF/HEVC dictionaries run
around the clock on GitHub Actions (5h15 sessions every 6 hours, auto-updating the [fuzzing badge](docs/fuzz-stats.json)):
`hevc`, `decode`, `parallel`, `container`, `cabac`, `encode`, `info`, `image_decoder`, `preview`, `gain_map`, and `av1`.

The encoder reconstructs pictures with the decoder's own code, and its tests check that the decoder
reproduces the encoder's reconstruction sample for sample.

## <img src="docs/icons/shield.svg" width="24" height="24" align="top"> Real-world compatibility

| Photo | Content | Result |
|---|---|---|
| iPhone 13 Pro | 4032×3024, 48-tile grid, HDR gain map, depth map | ✓ |
| iPhone 8 Plus | rotated 270° | correct orientation |
| iPhone 15 Pro | spatial (stereo) photo | ✓ |
| Samsung Galaxy S24 Ultra | 200 MP, 768 tiles | decoded (ffmpeg fails) |
| Xiaomi, Sony, others | grids, 8/10/12-bit, alpha | ✓ |
| Corrupted / truncated files | | clean errors, never a panic |

The remaining differences with ffmpeg are in heifer's favour: it honours the declared image sizes and
grid crops, and decodes the file's primary image rather than the largest one.

## <img src="docs/icons/gauge.svg" width="24" height="24" align="top"> Performance

Decode time on a 10-core Apple Silicon Mac (release build, median of several runs), compared with
`ffmpeg` decoding the same file:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/bench-decode-dark.svg">
  <img src="docs/images/bench-decode-light.svg" alt="Decode time: Xiaomi 5 MP 13 ms (ffmpeg 11), iPhone 12 MP 19 ms (ffmpeg 21), 48 MP 106 ms (ffmpeg 95), Galaxy 200 MP 0.19 s (ffmpeg fails)" width="100%">
</picture>

| Image | heifer | heifer, 1 thread | ffmpeg |
|---|---|---|---|
| Xiaomi, 5 MP | 13 ms | 64 ms | 11 ms |
| iPhone 13 Pro, 12 MP (48 tiles) | 19 ms | 104 ms | 21 ms |
| 8000×6000, 48 MP | 106 ms | 0.62 s | 95 ms |
| Galaxy S24 Ultra, 200 MP (768 tiles) | 0.19 s | 0.88 s | fails |
| In the browser (WebAssembly, 1 thread), 1280×854 | ~80 ms | | |

Grid tiles are decoded in parallel; the iPhone photo scales from 104 ms on 1 thread to 19 ms on 10:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/bench-scaling-dark.svg">
  <img src="docs/images/bench-scaling-light.svg" alt="Thread scaling on a 12 MP iPhone photo: 104 ms with 1 thread down to 19 ms with 10" width="100%">
</picture>

On multi-core machines heifer matches FFmpeg 9 on the 12 MP iPhone photo (and includes the
YCbCr-to-RGBA conversion that `ffmpeg -f null -` skips), stays 3–5× faster than `libheif`, and
decodes the 200 MP Galaxy photo where FFmpeg fails. The hot loops are written so that the compiler
vectorizes them (NEON, SSE/AVX), without any `unsafe` code.

**[Benchmarks against every other HEIC decoder and encoder](docs/BENCHMARKS.md)** (heic-rs,
heic, heic-decoder, zune-heic, still265, ffmpeg, libheif with libde265 and x265, Apple),
reproducible with `python3 benchmarks/run.py`.

### Comparison: `heifer` vs `libheif-rs`, `heic-rs` and `heic`

| | **`heifer`** | [`libheif-rs`](https://crates.io/crates/libheif-rs) (`libheif` C/C++) | [`heic-rs`](https://crates.io/crates/heic-rs) (`0.1.5`) | [`heic`](https://crates.io/crates/heic) (`0.1.6`) |
|---|---|---|---|---|
| Implementation & safety | **100 % safe Rust (`#![forbid(unsafe_code)]`)** | C/C++ FFI (`libheif` + `libde265` / `x265`) | Pure Rust | Pure Rust |
| C toolchain / `wasm32-unknown-unknown` | **None · builds to WASM** | Requires C/C++ `libheif` · no `wasm32-unknown-unknown` | None | None |
| License | **MIT OR Apache-2.0** | `LGPL-3.0` (`libheif`) / `GPL-2.0+` (`x265`) | MIT OR Apache-2.0 | `AGPL-3.0` or commercial |
| Scope | **HEIC decode + encode + `.heics` + `unci` + AVIF decode** | HEIC + AVIF / VVC / AVC / JPEG-in-HEIF | HEIC decode only | HEIC decode only |
| `image` crate (`ImageDecoder` / `ImageEncoder` / hooks) | **✓** | ✓ | – | – |
| Real test files decoded (of 55) | **52** (all valid files) | 52 | 43 (no 4:4:4 or `unci`) | 43 (refuses 200 MP; no `unci`) |
| Colours vs Apple (13-file suite, median / worst) | **50.2 / 49.3 dB** | 47.4–50.3 dB (4 real photos) | 48.1 / 39.7 dB | 47.0 / 32.6 dB |
| Apple + ISO 21496-1 HDR gain maps | **✓** (decode + encode) | ✓ | – | extraction only |
| Decode speed, 12 MP iPhone photo | **83 ms** (1 thread) · **15 ms** (10 threads) | `378 ms` (`heif-convert → PNG`) | 107 ms (1 thread) · 19 ms (10t) | 176 ms (1 thread) |
| Encoding size vs `libheif` (`x265`, equal PSNR) | **reference** (`-2.7%` vs `x265 slow`) | +20.5% larger on `photo12.png` | – | – |

`heifer` covers HEVC-coded HEIF, ISO/IEC 23001-17 `unci`, and AVIF (`av01`) in 100% safe Rust; choose `libheif-rs` only if you need VVC, AVC, AVIF encoding or JPEG-in-HEIF inside the same library.

## Migrating from `libheif-rs`

Replace `libheif-rs` in `Cargo.toml` and drop all C build / `pkg-config` dependencies:

```toml
# Cargo.toml
heifer = { version = "0.9", features = ["image"] }   # or default features without `image`
```

```rust
let bytes = std::fs::read("photo.heic")?;

// Decode (primary image with alpha & crop/rotation/mirror applied):
let image = heifer::decode(&bytes)?;                              // 16-bit RGBA samples
let rgba8 = heifer::decode_rgba8(&bytes, &Default::default())?;   // 8-bit RGBA (half memory)
let srgb  = heifer::decode_srgb(&bytes)?;                         // convert ICC / nclx to sRGB

// Metadata without decoding pixels (EXIF, XMP, ICC):
let meta = heifer::read_metadata(&bytes)?;

// Encode RGB/RGBA pixels to HEIC:
let heic = heifer::encode_rgba8(width, height, &rgba8.data, &heifer::EncodeOptions::default())?;

// Optional `image` crate hooks (`image::open("photo.heic")`):
heifer::image_crate::register_image_decoder_hooks();
```

| `libheif-rs` | `heifer` |
|---|---|
| `HeifContext::read_from_bytes` + `primary_image_handle` + `decode` | `heifer::decode(&bytes)` / `heifer::decode_rgba8(&bytes, &opts)` |
| sRGB output (default in `libheif`) | `heifer::decode_srgb(&bytes)` / `heifer::decode_srgb_rgba8(&bytes, &opts)` |
| `HeifContext::read_from_file` (streaming) | `heifer::decode_reader(file)` (`Read + Seek`) |
| `check_file_type` / `FileTypeResult` | `heifer::check_file_type` / `heifer::FileTypeResult` |
| `top_level_image_ids` | `heifer::decode_all(&bytes)` |
| `metadata_block_ids` / `metadata` | `heifer::read_metadata(&bytes)` (`.exif`, `.xmp`, `.icc_profile`) & `heifer::read_iptc(&bytes)` |
| `HeifContext::new` + `encode_image` | `heifer::encode`, `encode_rgb8`, `encode_rgba8`, `encode_with_metadata` |
| Image sequences (`.heics`) | `heifer::read_sequence` / `heifer::decode_sequence` / `heifer::encode_sequence` |
| `libheif_rs::integration::image::register_all_decoding_hooks` | `heifer::image_crate::register_image_decoder_hooks` |

See **[docs/MIGRATION.md](docs/MIGRATION.md)** for the full side-by-side guide, behavioural differences and migration checklist.

## <img src="docs/icons/workflow.svg" width="24" height="24" align="top"> Architecture

```text
 photo.heic ──▶ container ──▶ HEVC bitstream ──▶ HEVC decoder ──▶ assembly ──▶ RGB(A)
              (heifer-isobmff)   per tile        (heifer-hevc-dec)   (heifer)

 RGB(A) ──▶ YCbCr 4:2:0 tiles ──▶ HEVC encoder ──▶ HEIF writer ──▶ photo.heic
               (heifer)          (heifer-hevc-enc)  (heifer-isobmff)
```

1. **Container**: the ISOBMFF boxes are parsed into items and properties: grids, alpha planes, transforms, metadata.
2. **Bitstream**: each tile's HEVC data is extracted with its parameter sets.
3. **Decoding**: CABAC, intra prediction, inverse transforms, deblocking and SAO; grid tiles are decoded in parallel.
4. **Assembly**: tiles are stitched, alpha attached, YCbCr converted to RGB, and crop/rotation/mirror applied.

### Crates

```text
heifer-cli           the `heifer` command: conversions to and from HEIC / AVIF
heifer               decode(), encode(), read_info(), read_metadata(), image crate integration
├── heifer-isobmff   HEIF/AVIF container: reading and writing of boxes, items, properties, grids
├── heifer-hevc-dec  HEVC decoder: CABAC, intra prediction, transforms, deblocking, SAO
├── heifer-hevc-enc  HEVC intra encoder: mode decisions, transforms, CABAC
└── heifer-av1-dec   AV1 decoder: OBUs, CDF entropy coding, intra/inter/CDEF/loop restoration
```

The lower-level crates can be used directly, for example to extract an HEVC stream:

```rust
let file = heifer_isobmff::HeifFile::parse(&bytes)?;
let tiles = file.referenced_items(file.primary_id, b"dimg");
let hevc = file.hevc_bitstream(tiles[0])?;   // Annex B, decodable by heifer-hevc-dec or ffmpeg
```

Replacing `libheif-rs` in an existing project? See **[docs/MIGRATION.md](docs/MIGRATION.md)** for a
side-by-side API map, behavioural differences and a migration checklist.

## <img src="docs/icons/map.svg" width="24" height="24" align="top"> Versioning

heifer follows [semver](https://semver.org). From 0.4.0 on, a 0.x minor release (0.4 → 0.5) is
the only place breaking changes go, and they are listed first in the
[CHANGELOG](CHANGELOG.md); patch releases (0.4.0 → 0.4.1) only fix bugs or add features. Minor
releases are kept to a few a year, so pinning an exact version stays practical. Public enums
that may grow are `#[non_exhaustive]`.

**What semver covers.** The `heifer` crate, `heifer-isobmff`, the `encoder` module of
`heifer-hevc-enc`, and the documented items of `heifer-hevc-dec` (`decoder`, `sequence`, and the
items re-exported at its root: `Frame`, `DecodeOptions`, `SequenceDecoder`, `access_units`, ...).
The other modules of the two codec crates are hidden from the documentation: they are public only
because heifer's own crates and fuzz targets share them, and they may change in any release.

Prefer the construction methods of the option structs to struct literals:
`Options::new().with_max_threads(1)` keeps compiling when options are added, `Options { .. }`
may not.

## <img src="docs/icons/map.svg" width="24" height="24" align="top"> Roadmap

- [x] **0.1 — Decoder**: container, HEVC, conformance, real photos, metadata, `image`, WebAssembly, fuzzing
- [x] **HDR**: Apple gain maps (iPhone photos)
- [x] **HDR**: ISO 21496-1 gain maps (`tmap`)
- [x] **0.3 — Encoder**: HEIF writing, HEVC intra encoder, alpha, parallel tiles; `iloc` construction method 2
- [x] **0.3.1**: `image` crate encoder, metadata when encoding
- [x] **0.3.2**: compression on par with x265 `medium` (4×4 blocks, transform splits, RDOQ, sign data hiding)
- [x] **0.3.3**: 10-bit encoding (Main 10)
- [x] **0.3.8**: thumbnails, public benchmarks
- [x] **0.3.9**: files smaller than x265 `slow` and still265 Slow (SAO, 64×64 blocks, deeper transform trees, transform skip)
- [x] **0.3.15**: HDR gain map encoding (ISO 21496-1 `tmap`)
- [x] **0.3.16**: ICC colour management (`decode_srgb`; an ICC profile replaces `nclx` when encoding)
- [x] **IPTC** (#4) and decoding from a reader (#5)
- [x] **0.4**: 4:2:2 encoding, size targets, region annotations, decode-only builds
- [x] **0.5**: image sequences with P and B frames in display order, as `image` animations and GIF/APNG in the CLI
- [x] **0.6**: B-frame `.heics` encoding (`ctts`, GOP reordering), `auxl` alpha tracks, sequence size targets and keyframe intervals
- [x] **0.7**: hierarchical B-frames, TMVP, per-slice QP offsets, `EncodeSpeed` presets, 4:2:2 / 4:4:4 / lossless & 10-bit `.heics`, `ctts` v0 + `edts`/`elst`, full `.heics` CLI support
- [x] **0.8**: header-only `read_info` / `read_info_reader`, lazy limit-enforcing `HeifDecoder`, `#[non_exhaustive]` pre-1.0 API hardening, differential fuzz targets (`info`, `image_decoder`, `preview`, `gain_map`)
- [x] **0.9**: pure-Rust AV1 decoder (`heifer-av1-dec`, `avif` feature) wired into `heifer` with multi-threaded grid decoding, bounded previews, `clap`/`irot`/`imir`, `image` crate support, and `dav1d`-verified pixels

See [CHANGELOG.md](CHANGELOG.md) for details.

## <img src="docs/icons/wrench.svg" width="24" height="24" align="top"> Development

Contributions are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) lists the checks CI runs, the
project's scope, and how changes are tested. The notes below cover building, testing and
validating in more detail.

<details>
<summary>Building, testing and validating</summary>

```sh
./scripts/fetch-fixtures.sh      # sample HEIC files (not committed)
./scripts/fetch-real.sh          # real-world photos from pillow-heif's test suite (not committed)
cargo test --workspace --all-features
```

**Inspecting files**

```sh
cargo run -p heifer-isobmff --example dump -- photo.heic                       # box tree
cargo run -p heifer-isobmff --example info -- photo.heic --extract 1002 t.h265 # items, HEVC stream
cargo run -p heifer-hevc-dec --example params -- t.h265                        # parameter sets
cargo run --release -p heifer-hevc-dec --example decode -- t.h265 t.yuv        # raw YUV
```

**Conformance** (≈ 23 MB from itu.int, not committed)

```sh
./scripts/fetch-conformance.sh
cargo test --release -p heifer-hevc-dec --test conformance   # reference picture hashes
cargo build --release -p heifer-hevc-dec --example decode
./scripts/conformance.py                                     # comparison with ffmpeg
```

**Fuzzing** (nightly toolchain and `cargo install cargo-fuzz`)

```sh
./scripts/fetch-fuzz-corpus.sh   # libheif's fuzzing corpus as extra seeds
./scripts/fuzz.sh 8h             # all targets on all cores; Ctrl+C to stop
```

**WebAssembly demo** (`rustup target add wasm32-unknown-unknown`, `cargo install wasm-bindgen-cli --version 0.2.129`)

```sh
./scripts/build-demo.sh && python3 -m http.server -d demo/web 8000
```

**Releasing** — bump the version, update the CHANGELOG, push `main`, then tag:

```sh
git tag -a v0.9.0 -m "0.9.0 — what changed"
git push origin v0.9.0
```

The `Release` workflow creates the GitHub release, with the annotation as title and the matching
CHANGELOG section as notes, and publishes the workspace crates to crates.io via Trusted Publishing
(or manually in dependency order with `cargo publish --workspace` /
`heifer-isobmff`, `heifer-hevc-dec`, `heifer-hevc-enc`, `heifer`, `heifer-cli`).

</details>

## <img src="docs/icons/scale.svg" width="24" height="24" align="top"> License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.

**Patents.** HEVC is covered by patents. Heifer is an independent implementation for research and interoperability;
users are responsible for complying with applicable patent licensing in their jurisdiction.

**Acknowledgements.** Validation relies on the ITU-T HEVC conformance bitstreams, the test files of
[pillow-heif](https://github.com/bigcat88/pillow_heif) and [Nokia's HEIF samples](https://github.com/nokiatech/heif),
the fuzzing corpus of [libheif](https://github.com/strukturag/libheif), and [ffmpeg](https://ffmpeg.org) as a reference decoder.

---

<p align="center"><sub>Built with 💜 in safe Rust · <a href="https://harpelm.github.io/Heifer/">try the demo</a> · <a href="https://docs.rs/heifer">read the docs</a></sub></p>
