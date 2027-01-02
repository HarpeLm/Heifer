# Architecture

heifer is a pure-Rust HEIC/HEIF/AVIF/WebP codec suite. The constraints shape every
crate boundary below:

- **No C, no `unsafe`.** `unsafe_code = "forbid"` is a workspace lint, and no crate
  links a system codec.
- **WASM-ready.** Every crate builds for `wasm32-unknown-unknown`; the browser and
  Node entry point is the `heifer-js` package.
- **Small, bounded memory.** Untrusted input is validated before allocation, and the
  public `Options` / `PreviewOptions` cap pixels, memory and threads.
- **Additive API.** Public types are `#[non_exhaustive]` where they may grow, and a
  patch release does not change an existing signature.

## Crate map

```text
heifer-cli
└── heifer                  facade: features, format dispatch, colour, metadata, HDR
    ├── heifer-core         Image, Sample, DecodeControl — no dependencies
    ├── heifer-isobmff      ISOBMFF/HEIF container reader, writer and remuxer
    ├── heifer-hevc-dec     HEVC decoder
    ├── heifer-hevc-enc     HEVC encoder (depends on heifer-hevc-dec)
    ├── heifer-av1-dec      AV1 decoder
    ├── heifer-av1-enc      AV1 encoder (depends on heifer-av1-dec)
    ├── heifer-webp-dec     WebP decoder (VP8, VP8L, alpha, animation)
    ├── heifer-webp-enc     WebP encoder (depends on heifer-webp-dec)
    ├── heifer-tiff         TIFF decoder and encoder (depends on heifer-webp-dec, heifer-deflate, heifer-jpeg)
    ├── heifer-png          PNG and APNG decoder and encoder (depends on heifer-deflate)
    ├── heifer-jpeg         JPEG decoder and encoder, for thumbnails and heifer-tiff (depends on heifer-core)
    └── heifer-deflate      Deflate and zlib, both ways — no dependencies

npm/                        wasm-bindgen wrapper around heifer, published as heifer-js
```

## Crate responsibilities

### `heifer-core`

The dependency-free vocabulary shared by every codec: `Image` and `Sample`, plus
`DecodeControl` / `DecodeProgress` for cancellation and progress. It contains no
container, colour-management or codec code. `heifer` re-exports its types, so users
of the facade do not need to depend on it directly.

### `heifer-isobmff`

The ISO/IEC 14496-12 and 23008-12 layer: box parsing and writing, item properties,
grids and overlays, region items, tracks for `.heics`/`.avis` sequences, and lossless
metadata remuxing. It knows the HEIF item types but not how to decode a codec
bitstream, and it has no dependency on any codec crate.

WebP is not ISOBMFF: it uses its own RIFF container and is handled inside `heifer`,
not here.

### Codec crates

Each codec has a decoder crate and an encoder crate:

- `heifer-hevc-dec` / `heifer-hevc-enc`
- `heifer-av1-dec` / `heifer-av1-enc`
- `heifer-webp-dec` / `heifer-webp-enc`

`heifer-tiff` does both, and reads the WebP strips and tiles that TIFF files may have with
`heifer-webp-dec`. `heifer-jpeg` and `heifer-png` do both too. `heifer-tiff` reads and writes its
JPEG strips and tiles with `heifer-jpeg`. The Deflate data of TIFF and PNG are the work of
`heifer-deflate`.

A decoder crate owns only its bitstream and algorithm. An encoder crate may depend on
its decoder for shared types and analysis (HEVC and AV1 do; WebP does too), but codec
crates do not depend on `heifer-isobmff` or on another codec's encoder, `heifer-tiff` on
`heifer-jpeg` excepted. The HEVC and
AV1 decoders pull `heifer-isobmff` only as a dev-dependency, for end-to-end tests.

`heifer-core` is the only shared dependency, and only where a codec needs `Image`,
`Sample` or `DecodeControl`.

### `heifer` (facade)

The facade is the public library API. It:

- detects the file type (`ftyp` HEIF/AVIF, `RIFF` WebP or TIFF) and dispatches to the codec
  enabled by the features;
- owns the HEIF/AVIF glue: items, grids, overlays, previews, depth maps, auxiliary
  images, uncompressed (`unci`) items, sequences and metadata;
- performs colour management (ICC, nclx/CICP, Display P3, Rec. 2020, HDR gain maps
  and tone mapping);
- exposes encoding through `EncodeOptions::codec`, which selects HEVC, AV1, WebP or TIFF;
- integrates with the `image` crate behind the `image` feature;
- handles WebP still images and animations, and TIFF pages, through paths of their own.

The facade is feature-gated so a decode-only build does not compile an encoder or a
codec it does not need. Feature names follow the format (`heic`, `avif`, `webp`, `tiff`, `png`), with
`-encoder` for the encoder (`encoder` remains the HEIC encoder's historical name).

### `heifer-cli`

The `heifer` binary is a thin command layer over the facade and the `image` crate. It
converts between HEIC/AVIF/WebP/TIFF and PNG/JPEG/WebP/TIFF/BMP/GIF, exposes `info`,
`remux`, frames, regions, HDR tone mapping and metadata stripping, and never links
libheif. `p3_profile.rs` and `json.rs` are CLI-only helpers.

### `npm/` (`heifer-js`)

`npm/src/lib.rs` is the `wasm-bindgen` surface; `npm/*.js` are the JavaScript entry
points (`index.js`, `heic2any.js`, `heic-to.js`, `avif.js`, `canvas.js`). The build
script compiles the wasm target, gzips it and embeds it as base64, so the published
package is self-contained and needs no `libheif` wasm next to it.

## Feature graph

`heifer`'s defaults are `heic`, `encoder`, `avif` and `unci-compression`. The optional
features are:

| Feature | Enables | Implies |
|---|---|---|
| `heic` | HEIC/`.heics` decoding | `heifer-hevc-dec` |
| `encoder` | HEIC/`.heics` encoding | `heic`, `heifer-hevc-enc` |
| `avif` | AVIF/`.avis` decoding | `heifer-av1-dec` |
| `avif-encoder` | AVIF encoding via `EncodeOptions::codec` | `encoder`, `avif`, `heifer-av1-enc` |
| `webp` | WebP decoding, still and animated | `heifer-webp-dec` |
| `webp-encoder` | WebP encoding via `EncodeOptions::codec` | `encoder`, `webp`, `heifer-webp-enc` |
| `tiff` | TIFF and BigTIFF decoding | `heifer-tiff` |
| `tiff-encoder` | TIFF encoding via `EncodeOptions::codec` | `encoder`, `tiff` |
| `png` | PNG and APNG decoding | `heifer-png` |
| `png-encoder` | PNG and APNG encoding via `EncodeOptions::codec` | `encoder`, `png` |
| `image` | `image` crate decoder, encoder and `image::open` hooks | `image` 0.25 |
| `unci-compression` | compressed `unci` items (`defl`, `zlib`, `brot`) | `heifer-deflate`, `brotli-decompressor` |

Decode-only builds use `default-features = false` plus the formats to read, for
example `features = ["heic", "avif"]`. CI checks each format and encoder combination
on its own, including the wasm target.

## Decode and encode paths

### HEIF/AVIF

1. `check_file_type` reads the first bytes and classifies the file.
2. `heifer_isobmff::HeifFile` parses the boxes and item properties.
3. The facade collects the primary item, grid tiles, overlays, alpha/depth/gain-map
   auxiliaries or the sequence track.
4. The matching decoder produces planes or frames; `heifer` converts them to the
   requested colour space and packs RGB/RGBA.
5. Metadata (EXIF, XMP, ICC, IPTC, CICP) is read from the container, not from the
   codec bitstream.

### WebP

1. The RIFF container is parsed inside `heifer`.
2. VP8 (lossy), VP8L (lossless), alpha and animation frames go through
   `heifer-webp-dec`.
3. An animation is exposed as a sequence; its first frame is the still image.
4. HEIF-only operations (regions, thumbnails, auxiliary images, gain maps, HDR,
   lossless metadata edits) return `Error::Unsupported` for WebP.

### TIFF

1. `heifer-tiff` parses the file and decodes its strips or tiles. `heifer` reads the file whole,
   from a reader too.
2. `decode_all` gives every page, and the other functions the first one.
3. Like WebP, TIFF has no HEIF-only operation. Regions of large files are read with
   `heifer_tiff::Decoder`.

### Encode

`Image` plus `EncodeOptions` select the codec (`EncodeCodec`), quality, speed, chroma
format and metadata actions. The codec encoder produces item/frame data; the facade
writes a HEIF/AVIF container through `heifer-isobmff` or a RIFF WebP file, including
alpha, sequences and metadata. The CLI adds the `image`-crate formats around this
path.

## Versioning and releases

A crate gets a new version only when it changes:

- the version of the release lives in the root `Cargo.toml`: `heifer`, `heifer-cli` and
  `heifer-js` have it. Every other crate has its own in its `Cargo.toml`;
- path dependencies use exact `=X.Y.Z` constraints because crates use each other's
  internals, which may change in any release. So a crate also gets a new version when a
  crate it uses does. `scripts/check-versions.sh`, run by CI, checks both rules;
- one tag (`vX.Y.Z`, the version of `heifer`) releases everything that has a new version.
  There are no per-crate tags.

Pushing the tag starts two workflows:

- `Release` (`release.yml`, generated by cargo-dist): builds the CLI archives and
  installers, creates the GitHub release, publishes the crates to crates.io in
  dependency order, and publishes the CLI npm package;
- `Publish heifer-js` (`publish-npm.yml`): builds the wasm package and publishes
  `heifer-js` with npm trusted publishing (OIDC, environment `npm`), skipping a
  version that already exists.

The release steps and verification commands are in
[CONTRIBUTING.md](../CONTRIBUTING.md) and [COMMANDS.md](../COMMANDS.md).

## Tests, conformance and fuzzing

- Unit tests live next to the code; end-to-end tests live in `crates/heifer/tests/`
  and in the codec crates.
- HEVC conformance streams are compared bit-exactly, and random streams of `tools/random-hevc`
  with the reference software, which also reads what the encoder writes; AV1 output is compared with
  dav1d; WebP is compared with `cwebp`, `dwebp`, `webpinfo` and `webpmux`.
- `fuzz/` holds the cargo-fuzz targets and `fuzz/regressions/` the minimized crashes;
  a parser change runs the affected target for at least 30 minutes.
- CI runs rustfmt, clippy for every feature combination, the test suite, rustdoc with
  `-D warnings`, the wasm build and `cargo-semver-checks`.

## Adding a codec

A new codec keeps the same shape:

1. add `heifer-<codec>-dec` and `heifer-<codec>-enc` crates;
2. add optional dependencies and `codec` / `codec-encoder` features to `heifer`;
3. dispatch it from `check_file_type`, the decode path and `EncodeOptions::codec`;
4. add tests, conformance data and a fuzz target;
5. document the feature, the limitations and the migration path.

The workspace stays `#![forbid(unsafe_code)]`, dependency-free in `heifer-core`, and
free of C build steps.
