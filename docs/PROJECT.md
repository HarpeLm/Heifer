# Project definition

heifer today is a pure-Rust HEIC/HEIF, AVIF and WebP library. The long-term goal is broader:
**replace the `image` crate** — offer everything it offers, plus what it cannot do — with every
encoder and decoder written from scratch in safe Rust.

This document records the decisions that define that work. It is the reference for new codec
crates, API changes and benchmarks.

## Mission

1. Cover every format and capability of `image` with heifer-native code.
2. Keep and extend heifer's differentiators: HEIC/HEIF, AVIF and WebP encoding, HDR and gain maps,
   auxiliary images, image sequences, bounded decoding, colour management and WASM.
3. Be first in decoding and encoding benchmarks, at equal quality, against the best reference
   implementations.
4. Ship code that is 100% safe Rust, with no C toolchain and no `unsafe`.

## Safety

- Every heifer crate has `#![forbid(unsafe_code)]`; the workspace already forbids `unsafe_code`.
- No `#[allow(unsafe_code)]`, no SIMD intrinsics, no assembly, no C or C++ dependency.
- Stable Rust only. `portable_simd` is nightly and is not used.
- Malformed input returns an `Error`; it never panics.
- Performance comes from algorithms, memory layout, compiler auto-vectorisation, per-pixel-format
  specialisation and multi-threading, not from unsafe code.

### Two safety phases

1. **Now:** 100% safe in heifer's own code. Low-level primitives that contain `unsafe`
   internally may stay as runtime dependencies: Deflate/zlib (`miniz_oxide`), Brotli
   (`brotli-decompressor`) and the WASM tooling (`wasm-bindgen`).
2. **Later, during the rewrite:** make the whole shipped binary safe by removing or rewriting
   every dependency that contains `unsafe`. This includes a safe Brotli decoder and, if needed,
   a WASM binding layer without `wasm-bindgen`.

`miniz_oxide` is already safe (`#![forbid(unsafe_code)]`). `brotli-decompressor` and
`wasm-bindgen` currently contain `unsafe` internally and are the first targets of phase 2.

## Dependencies

- **Runtime:** zero external codec/image dependency. No `image`, `png`, `tiff`, `gif`,
  `image-webp`, `zune-jpeg`, `ravif`, `dav1d` or similar in the shipped crates.
- **Allowed low-level primitives:** Deflate/zlib and Brotli, until phase 2 rewrites them.
- **Allowed tooling:** `wasm-bindgen`, until phase 2 replaces it.
- **Dev-dependencies:** `image` and other reference implementations are allowed as test oracles.
  They are never compiled into the shipped product.
- **Internal dependencies:** heifer crates may depend on each other, following the existing
  `heifer-<codec>-dec` / `heifer-<codec>-enc` layout.
- The optional `image` integration feature remains an opt-in interoperability bridge. It is never
  enabled by default, and it can be removed once heifer covers the same use cases.

## API strategy

The goal is **functional parity**, not a drop-in replacement of `image`'s API.

- Keep heifer's vocabulary: `Image`, `Sample`, `DecodeControl`, `DecodeProgress`, `Options`,
  `Error`, `EncodeOptions`, `EncodeCodec`, `EncodeFormat`, `EncodeSpeed`, `read_info`, `decode`,
  `encode`, sequences and auxiliary images.
- Add the missing capabilities in that vocabulary: generic pixel layouts (gray, RGB, RGBA, 16-bit,
  float), unified decoding/encoding traits or functions, metadata, orientation, limits, image
  operations (resize, crop, rotate, flip, filters, sampling, palette/dither).
- Do not introduce an `image`-compatible facade by default. A compatibility layer may be added
  later as a separate crate if it is useful, without changing heifer's public API.
- Public API changes are additive. Existing signatures are not broken in patch releases.

## Format coverage

| Format | Status | Priority | Notes |
|---|---|---|---|
| HEIC / HEIF | done | — | HEVC decode/encode, grids, alpha, depth, gain maps, sequences |
| AVIF | done | — | AV1 decode/encode, sequences |
| WebP | being finalised | — | lossy, lossless, alpha, animation |
| TIFF | being finalised | 1 | 1 to 64 bits, floating point, pages, BigTIFF; see `crates/heifer-tiff/README.md` |
| PNG / APNG | being finalised | 2 | zlib, filters, palette, 16-bit, interlace, animation; see `crates/heifer-png/README.md` |
| BMP, ICO, PNM, TGA, QOI, farbfeld, HDR | to write | 3 | small, mostly independent formats |
| GIF | to write | 4 | LZW, palette, animation, colour quantisation |
| JPEG | being finalised | 5 | baseline and progressive, every sampling, metadata; see `crates/heifer-jpeg/README.md` |
| OpenEXR, DDS/BCn, PCX | to write | 6 | larger or niche formats |

Each codec must provide the equivalent of what `image` exposes for that format: decode, encode
where `image` encodes, animation or multi-page where `image` supports it, metadata and colour
handling, and the same practical pixel formats.

## Architecture

- `heifer-core`: shared types — `Image`, `Sample`, `DecodeControl`, `DecodeProgress`, and the
  generic pixel/buffer additions needed by the new codecs.
- `heifer-isobmff`: HEIF/ISOBMFF container.
- `heifer-<codec>-dec` / `heifer-<codec>-enc`: one crate per codec family, with no external codec
  dependency. Simple formats may use a single crate.
- `heifer`: the unified facade, feature-gated by codec, with format sniffing, info, decode,
  encode, metadata and image operations.
- `heifer-cli`: the command-line converter. It must stop depending on `image` and `png` and use
  heifer's own codecs instead.
- `heifer-js`: the WASM package, kept optional and built separately so the main bundle stays small.

New codec work happens in an isolated worktree or branch until it is ready to merge, so that
concurrent work on HEVC, AV1, WebP and ISOBMFF is not disturbed.

## Performance doctrine

"First" is a requirement of done, not a bonus. It is measured per format and per axis:

| Axis | Measurement |
|---|---|
| Decode speed | median time on a fixed corpus, 1 thread and all cores |
| Decode memory | peak memory, including bounded preview and region decoding |
| Encode speed | median time at fixed quality, 1 thread and all cores |
| Encode quality | PSNR, SSIM and quality/bitrate curves (BD-rate) at comparable size |
| Encode size | output size at equal quality |
| WASM | bundle size and runtime speed in Node and the browser |

Rules:

- Compare against the strongest reference for each format: libheif/x265, dav1d/libavif/aom/svt-av1,
  libwebp, libpng/zlib, libjpeg-turbo/mozjpeg, libtiff, giflib, and `image` where it is relevant.
- "First" means dominating the reference on the measured axis **at equal quality**. Lowering
  quality to win speed is not a win.
- When there is a genuine trade-off, publish the Pareto frontier instead of hiding it.
- Benchmarks are part of each codec's definition of done, not a later documentation task.
- Results are reproducible: fixed corpus, documented reference machine, release profile with LTO,
  median of several runs, and tracked JSON results.
- A regression check runs in CI or in a dedicated benchmark job where noise allows it.
- If safe stable Rust cannot beat hand-written C SIMD on a specific axis, the gap is documented
  and the algorithm is improved; the safety rule is never relaxed.

## Quality and robustness

Every new codec crate follows the existing codec rules:

- `#![forbid(unsafe_code)]` and no external codec dependency.
- Bounded memory and pixel budgets; hostile files return errors.
- Synthetic tests plus real-file conformance tests where a reference exists.
- A fuzz target before the crate is considered complete.
- Public items documented; no `#[allow(...)]` without a written reason.
- MIT or Apache-2.0 licence, matching the workspace.

## Roadmap

1. Write this definition into the repository and align the scope docs after the WebP release.
2. Extend `heifer-core` with the generic image model needed by non-HEIF formats.
3. Write `heifer-tiff` (baseline first) in an isolated worktree.
4. Write PNG/APNG, then the small formats, GIF and JPEG.
5. Add image operations and the unified facade.
6. Replace `image` and `png` in the CLI.
7. Finish the safe-binary phase: safe Brotli, no unsafe dependency in the shipped product.
8. Keep HEIC, AVIF and WebP at the top of their benchmarks throughout.

## Decision log

- 2026-12: replace `image` functionally, not API-for-API.
- 2026-12: zero runtime codec/image dependencies; Deflate, Brotli and WASM tooling are the only
  allowed exceptions for now.
- 2026-12: 100% safe in heifer's code now; the whole shipped binary becomes safe during the
  rewrite.
- 2026-12: performance target is first place in decode and encode, measured at equal quality.
