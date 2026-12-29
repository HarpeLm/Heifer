# Migrating from `libheif-rs` to `heifer`

This guide is for crates and applications that decode or encode HEIC/HEIF through
[`libheif-rs`](https://crates.io/crates/libheif-rs) (a safe wrapper around the C/C++
`libheif` and `libde265`) and want to switch to `heifer`, a pure-Rust implementation.

You usually switch for one of these reasons:

- **Licence**: `libheif` is LGPL-3. `heifer` is `MIT OR Apache-2.0`.
- **No C toolchain**: `heifer` has no build script, no `pkg-config`, no system library.
  It cross-compiles and builds for `wasm32-unknown-unknown` and `musl` out of the box.
- **Safety and limits**: `heifer` uses `#![forbid(unsafe_code)]`, checks sizes before allocating,
  and protects against crafted derived-image cycles.
- **Correctness**: bit-exact on the 205 HEVC conformance streams, and identical to
  `dav1d` on all 210 `av1-avif` items (with film grain and quantizer matrices).

The two APIs are shaped differently, so the switch is a rewrite of the call sites, not a
one-line rename. This guide keeps the change mechanical.

For a complete runnable side-by-side program (decode to interleaved RGBA, read EXIF, list
auxiliary images, and save a PNG with the `image` crate), see
[`crates/heifer/examples/from_libheif.rs`](../crates/heifer/examples/from_libheif.rs):

```sh
cargo run -p heifer --example from_libheif --features image -- photo.heic out.png
```

> `heifer` decodes **HEIC/HEIF (HEVC)** and **AVIF (AV1)** and encodes both.
> It is not a drop-in for `libheif` pipelines that rely on VVC (`vvc1`), H.264-in-HEIF (`avci`),
> JPEG/J2K-in-HEIF, multi-layer HEVC, or runtime plugins. See
> [What you give up](#what-you-give-up) before you start.

## Contents

- [Cargo.toml](#cargotoml)
- [Decode a file](#decode-a-file)
- [Thumbnails and bounded-memory previews](#thumbnails-and-bounded-memory-previews)
- [Check the file type](#check-the-file-type)
- [Multiple images](#multiple-images)
- [Metadata: EXIF, XMP, ICC, IPTC, CICP](#metadata-exif-xmp-icc-iptc-cicp)
- [Encode a file](#encode-a-file)
- [The `image` crate hooks](#the-image-crate-hooks)
- [HDR gain maps](#hdr-gain-maps)
- [Error handling](#error-handling)
- [API map](#api-map)
- [Behavioural differences](#behavioural-differences)
- [What you give up](#what-you-give-up)
- [Migration checklist](#migration-checklist)

## Cargo.toml

```toml
# before
[dependencies]
libheif-rs = "3"
libheif-sys = "1"          # only if referenced directly

# after (full: HEIC/HEIF/AVIF decode + HEIC encode)
[dependencies]
heifer = "1"

# or decode-only (HEIC + AVIF, smaller dependency tree):
# heifer = { version = "1", default-features = false, features = ["heic", "avif"] }

# or HEIC decode-only (no encoder, no AV1):
# heifer = { version = "1", default-features = false, features = ["heic"] }

# or AVIF decode-only (no HEVC code at all):
# heifer = { version = "1", default-features = false, features = ["avif"] }
```

`heifer` needs Rust **1.88** (edition 2024, let chains) and has no non-Rust dependencies. To confirm
the C dependency really is gone:

```sh
cargo tree | grep -i heif          # only `heifer` and its crates
cargo build --target wasm32-unknown-unknown   # builds without a C toolchain
```

## Decode a file

`libheif-rs` opens a context, gets an image handle, then decodes that handle into a
`ColorSpace`. `heifer` decodes the primary image in one call.

```rust
// before — libheif-rs
use libheif_rs::{ColorSpace, HeifContext, LibHeif, RgbChroma};

let lib_heif = LibHeif::new();
let ctx = HeifContext::read_from_file("./photo.heic")?;
let handle = ctx.primary_image_handle()?;
let image = lib_heif.decode(&handle, ColorSpace::Rgb(RgbChroma::Rgba), None)?;

let planes = image.planes();
let plane = planes.interleaved.unwrap();   // RGBA bytes, `stride` per row
```

```rust
// after — heifer
let bytes = std::fs::read("./photo.heic")?;
let image = heifer::decode(&bytes)?;       // interleaved RGBA, u16 samples

let rgba: Vec<u8> = image.to_rgba8();      // or image.to_rgb8()
println!("{}x{} {}bpp alpha={}", image.width, image.height, image.bit_depth, image.has_alpha);
```

`heifer::Image` is **interleaved RGBA**, always four channels, so there is no plane
juggling and no `stride` to track: the samples are contiguous, `4` per pixel, row-major.
`Image::data` holds `u16` samples at `Image::bit_depth` bits; `to_rgba8`/`to_rgb8` narrow
to 8-bit `u8`.

Decode straight to 8-bit (half the memory) with `decode_rgba8`:

```rust
let image: heifer::Image<u8> = heifer::decode_rgba8(&bytes, &heifer::Options::default())?;
let rgba: &[u8] = &image.data;              // ready to upload / save
```

If you want `libheif`'s default sRGB conversion (ICC profiles, `nclx`/VUI, plus PQ/HLG tone
mapping) and prefer streaming from a file without reading the whole container into memory first:

```rust
use std::fs::File;
use std::io::BufReader;

let reader = BufReader::new(File::open("./photo.heic")?);
let options = heifer::Options::new().with_fallback_to_coded_color(true);
let image: heifer::Image<u8> = heifer::decode_reader_srgb_rgba8(reader, &options)?;
```

From a byte slice, `heifer::decode_srgb_rgba8(&bytes, &options)` does the same.

## Thumbnails and bounded-memory previews

For file managers and photo galleries, decoding a 48–200 MP grid just to downscale it afterwards
wastes hundreds of megabytes. `heifer` gives you two faster paths:

1. **Bounded-memory downscaled preview** (`decode_preview_rgba8` / `decode_reader_preview_rgba8`):
   decodes plain HEVC grid tiles directly into the target preview buffer and converts to sRGB,
   keeping peak RAM bounded by a single tile plus the preview:

```rust
use std::fs::File;
use std::io::BufReader;

let reader = BufReader::new(File::open("./photo.heic")?);
let decode = heifer::Options::new().with_fallback_to_coded_color(true);
let preview_opts = heifer::PreviewOptions::new(640, 640).with_decode_options(decode);
let preview: heifer::Image<u8> = heifer::decode_reader_preview_rgba8(reader, &preview_opts)?;
```

2. **Embedded thumbnails** (replacing `primary.thumbnail_ids()`):

```rust
// Quickest option: decodes the smallest embedded `thmb` item, if any.
if let Some(thumb) = heifer::decode_thumbnail(&bytes)? {
    let rgba = thumb.to_rgba8();
}

// Or pick a thumbnail meeting a minimum size threshold:
let file = heifer::HeifFile::parse(&bytes)?;
for id in file.referencing_items(file.primary_id, b"thmb") {
    if let Ok(Some((w, h))) = file.image_size(*id) {
        if w.min(h) >= 256 {
            let thumb = heifer::decode_item(&file, *id, &Default::default())?;
            break;
        }
    }
}
```

## Check the file type

`libheif-rs` exposes `check_file_type(&bytes)` to validate a file before decoding it.
`heifer::check_file_type` returns the same four variants, with `Supported` meaning a container
brand `heifer` decodes.

```rust
// before — libheif-rs
use libheif_rs::{check_file_type, FileTypeResult};

// after — heifer
use heifer::{check_file_type, FileTypeResult};

let mut file = std::fs::File::open("./photo.heic")?;
let mut head = [0; 12];
std::io::Read::read_exact(&mut file, &mut head)?;

match check_file_type(&head) {
    FileTypeResult::Supported => { /* decode it */ }
    FileTypeResult::No => { /* not a HEIF file */ }
    FileTypeResult::Unsupported | FileTypeResult::MayBe => { /* unsupported or unknown */ }
}
```

Only the first 12 bytes are needed (box size, `ftyp`, major brand); any more are ignored. As
in `libheif`, only the major brand is read: `heic`/`heix`, HEVC image sequences (`hevc`, `hevx`),
and AV1 images (`avif`) are `Supported`; generic `mif1`/`mif2`/`msf1` containers are `MayBe`;
other brands (`.avis`, JPEG, JPEG 2000, multi-layer HEVC `heim`/`heis`) are `Unsupported`.

## Multiple images

Some files hold several top-level pictures: bursts, "collections", and Apple dynamic HEIF
(a still plus its variants). `libheif-rs` enumerates them with `top_level_image_ids` and
decodes each handle. `heifer` does the same in one call, skipping each picture's
thumbnails, grid tiles and auxiliary planes:

```rust
// before — libheif-rs
let ids = ctx.top_level_image_ids()?;
for id in ids {
    let handle = ctx.image_handle(&id)?;
    let image = lib_heif.decode(&handle, ColorSpace::Rgb(RgbChroma::Rgba), None)?;
    // ...
}
```

```rust
// after — heifer
let images: Vec<heifer::Image> = heifer::decode_all(&bytes)?;   // one per picture
```

Most files hold a single image, so `decode_all` returns one image, identical to `decode`.
For 8-bit sRGB output, use `decode_all_srgb_rgba8(&bytes, &Options::default())`. If you need
to inspect the item list first, the container exposes it directly:

```rust
let file = heifer::HeifFile::parse(&bytes)?;
for id in file.top_level_image_ids() {
    let image = heifer::decode_item(&file, id, &Default::default())?;
}
```

## Metadata: EXIF, XMP, ICC, IPTC, CICP

`libheif-rs` walks metadata blocks by type on the handle. `heifer` reads EXIF, XMP, IPTC, and
the ICC profile at once, without decoding pixels (or via `read_metadata_reader` from `Read + Seek`).

```rust
// before — libheif-rs
let handle = ctx.primary_image_handle()?;
let mut ids = vec![0; 1];
handle.metadata_block_ids(&mut ids, b"Exif");
let exif: Vec<u8> = handle.metadata(ids[0])?;
```

```rust
// after — heifer
let meta = heifer::read_metadata(&bytes)?;
let exif: Option<Vec<u8>> = meta.exif;         // raw TIFF
let xmp:  Option<Vec<u8>> = meta.xmp;          // XML packet
let icc:  Option<Vec<u8>> = meta.icc_profile;  // embedded ICC profile
let iptc: Option<Vec<u8>> = meta.iptc;         // raw IPTC-IIM block (parsed via heifer::Iptc::parse)
```

`heifer::read_metadata` never decodes the picture, so it is cheap. To inspect dimensions, bit
depth, alpha presence and container kind (`heic`/`heif`/`heics`/`avif`/`webp`/`tiff`) without decoding pixels
either, use `read_info` (or `read_info_reader` from a `Read + Seek`):

```rust
let info = heifer::read_info(&bytes)?;
println!("{}×{}, {}-bit, alpha: {}", info.width, info.height, info.bit_depth, info.has_alpha);
```

There is also a tiny bounds-checked EXIF reader for common tags:

```rust
if let Some(e) = meta.exif_fields() {
    // e.g. e.orientation(), camera make/model, date...
}
```

### Raw colour tags (ICC + CICP / `nclx`)

If your renderer manages wide-gamut display profiles itself (for example passing an ICC profile
or H.273 CICP codes to GTK/Vulkan instead of calling `decode_srgb`), replace
`handle.color_profile_raw()` and `handle.color_profile_nclx()` with `meta.icc_profile` and
the `heifer-isobmff` crate directly:

```rust
use heifer_isobmff::HeifFile;
use heifer_isobmff::boxes::{ColorInfo, Property};

let file = HeifFile::parse(&bytes)?;
let icc: Option<&[u8]> = file.icc_profile(file.primary_id)?;
let nclx = file.item_properties(file.primary_id)?.find_map(|p| match p {
    Property::Color(ColorInfo::Nclx { primaries, transfer, .. }) => Some((*primaries, *transfer)),
    _ => None,
});
```

## Encode a file

`libheif-rs` builds an `Image` plane by plane, picks an encoder, then `encode_image`.
`heifer` takes the pixels directly.

```rust
// before — libheif-rs
use libheif_rs::{
    Channel, ColorSpace, CompressionFormat, EncoderQuality, HeifContext, Image, RgbChroma,
};

let mut image = Image::new(w, h, ColorSpace::Rgb(RgbChroma::C444))?;
image.create_plane(Channel::R, w, h, 8)?;
image.create_plane(Channel::G, w, h, 8)?;
image.create_plane(Channel::B, w, h, 8)?;
// ... fill planes.r/g/b ...

let mut ctx = HeifContext::new()?;
let mut encoder = ctx.encoder_for_format(CompressionFormat::Hevc)?;
encoder.set_quality(EncoderQuality::Lossy(80))?;
ctx.encode_image(&mut image, &mut encoder, None)?;
let bytes = ctx.write_to_bytes()?;
```

```rust
// after — heifer, from 8-bit RGB(A) slices
let bytes = heifer::encode_rgb8(w, h, &rgb, &heifer::EncodeOptions::default())?;
// or: heifer::encode_rgba8(w, h, &rgba, &options)?, and encode_bgr8, encode_bgra8, encode_gray8

// or from a decoded / built `heifer::Image` (keeps 10-bit when bit_depth > 8)
let bytes = heifer::encode(&image, &heifer::EncodeOptions::new().with_quality(80))?;
```

Build options with `EncodeOptions::new().with_*` (`quality`, `max_threads`, `keyframe_interval`,
`b_frames`, `speed`). Sequences have no B-frames by default, as macOS does not show those that have
some. Keeping the original metadata is one more call:

```rust
let (image, meta) = (heifer::decode(&bytes)?, heifer::read_metadata(&bytes)?);
let out = heifer::encode_with_metadata(&image, &meta, &heifer::EncodeOptions::default())?;
```

`libheif-rs` chooses 4:4:4 with `RgbChroma::C444` and lossless coding with
`EncoderQuality::Lossless`; in `heifer` both are an `EncodeFormat`:

```rust
// Full-resolution chroma (HEVC Range Extensions profile 4).
let sharp = heifer::encode_rgb8(
    w, h, &rgb, &options.with_format(heifer::EncodeFormat::Ycbcr444))?;
// Exact RGB, coded as GBR 4:4:4 without transform or quantization.
let exact = heifer::encode_rgb8(
    w, h, &rgb, &options.with_format(heifer::EncodeFormat::Lossless))?;
```

Every encoding function follows `EncodeOptions::format`, 4:2:0 by default. HEIC files hold 10 bits
per sample at most: lossless coding of an image that needs more is an error, unless
`with_bit_depth(10)` accepts the loss. PNG and TIFF files keep 16 bits.

The pixels of a decoded image are already upright, so `encode_with_metadata` rewrites the
EXIF orientation tag to `1`; no viewer will rotate the result twice. `HeifEncoder`, for the `image`
crate, takes pixels as stored: its HEIC and AVIF files are shown as the EXIF orientation says. If
you already turned the pixels, reset the tag first with `Orientation::remove_from_exif_chunk`.

## The `image` crate hooks

`libheif-rs` registers decoding hooks through `libheif_rs::integration::image`. `heifer`
mirrors that so `image::open` / `ImageReader` can read `.heic`:

```rust
// before
use libheif_rs::integration::image::register_all_decoding_hooks;
register_all_decoding_hooks();
```

```rust
// after
heifer::image_crate::register_image_decoder_hooks();     // returns bool
// with options: register_image_decoder_hooks_with_options(heifer::Options::default())
```

If you use `libheif-rs`'s `ImageEncoder`, the equivalent is
`heifer::image_crate::HeifEncoder`, which implements `image::ImageEncoder`:

```rust
use heifer::image_crate::HeifEncoder;
use image::{ExtendedColorType, ImageEncoder};

let mut out = Vec::new();
let mut encoder = HeifEncoder::with_options(&mut out, heifer::EncodeOptions::new());
encoder.set_icc_profile(icc)?;
encoder.set_exif_metadata(exif)?;
encoder.write_image(&rgb, width, height, ExtendedColorType::Rgb8)?;
```

It borrows the pixels, so prefer it to `encode_with_metadata` for large RGB images: the latter takes
an `Image`, of 16-bit RGBA samples. For 16-bit RGB, give the samples as bytes in native order (e.g.
`bytemuck::cast_slice(&rgb16)`) and `ExtendedColorType::Rgb16`.

## HDR gain maps

`libheif` reads gain maps through its auxiliary/metadata machinery. `heifer` exposes them
directly:

```rust
let hdr: heifer::HdrImage = heifer::decode_hdr(&bytes)?;   // f32 linear light + headroom
// or inspect the map without applying it:
let map: Option<heifer::GainMap> = heifer::read_gain_map(&bytes)?;
```

Re-encoding an HDR photo as a HEIC with an ISO 21496-1 `tmap` gain map:

```rust
let out = heifer::encode_hdr(&base, &hdr, &heifer::EncodeOptions::default())?;
```

## Auxiliary images (depth maps, alpha planes)

`libheif` exposes auxiliary images through `HeifImageHandle::auxiliary_images` and
`get_aux_image`. `heifer` lists them and decodes one by ID or by type:

```rust
for aux in heifer::auxiliary_images(&bytes)? {
    // id, item type, auxC URN, width, height, bit depth
    println!("{}: {}x{} ({} bits)", aux.urn, aux.width, aux.height, aux.bit_depth);
    if aux.is_depth() {
        let map = heifer::decode_auxiliary(&bytes, aux.id)?;
    }
}

// Or directly by type, None when the file has no such auxiliary image:
let depth = heifer::decode_auxiliary_urn(&bytes, heifer::DEPTH_URN)?;
```

Each auxiliary image is decoded with its own `clap`/`irot`/`imir` properties; the transforms of
the primary image are not applied on top. `item_auxiliary_images` does the same for an image
other than the primary, and `decode_all` still returns only top-level images.

Uncompressed images (`unci`, ISO/IEC 23001-17) are decoded by `decode`, and by `decode_auxiliary`
when they are auxiliary images. One to four unsigned components of 1 to 16 bits are supported,
with the component, pixel, row, mixed and tile-component interleave modes, tiles, 4:2:2 / 4:2:0 /
4:1:1 subsampling, and the component, pixel, row and tile alignments declared by `uncC`. The
`cmpd` component descriptions say what each component holds; without `cmpd`, the usual RGB, RGBA,
mono and mono plus alpha layouts are assumed. RGB is copied as is, and YCbCr uses the same colour
conversion as HEVC. Blocks, floating-point or signed samples, little-endian samples and generic
compression (`cmpC`) are refused as `Unsupported`.

## Error handling

`libheif-rs` returns `HeifError` (an error code + sub-code from C). `heifer` returns a
typed [`heifer::Error`](https://docs.rs/heifer/latest/heifer/enum.Error.html):

| Variant | Meaning |
|---|---|
| `Error::Container` | the HEIF container is invalid |
| `Error::Hevc` | the HEVC bitstream could not be decoded |
| `Error::Av1` | the AV1 bitstream could not be decoded (`avif` feature) |
| `Error::WebP` | the WebP file could not be decoded (`webp` feature) |
| `Error::Tiff` | the TIFF file could not be decoded or encoded (`tiff` feature) |
| `Error::Encode` | HEVC encoding failed (`encoder` feature) |
| `Error::WebPEncode` | WebP encoding failed (`webp-encoder` feature) |
| `Error::Unsupported(String)` | a feature `heifer` does not implement yet (e.g. a non-RGB, non-grey ICC profile such as CMYK/Lab) |
| `Error::Invalid(&'static str)` | the file is internally inconsistent |

```rust
match heifer::decode(&bytes) {
    Ok(image) => { /* ... */ }
    Err(heifer::Error::Unsupported(feature)) => { /* fall back, or report */ }
    Err(e) => return Err(e.into()),
}
```

## API map

| `libheif-rs` | `heifer` |
|---|---|
| `LibHeif::new()` | — (no global state; nothing to initialise) |
| `HeifContext::read_from_file(path)` | `File::open(path)` → `decode_reader*` (or `std::fs::read` → `decode*`) |
| `HeifContext::read_from_bytes(bytes)` | `heifer::decode(bytes)` / `decode_rgba8` / `decode_srgb_rgba8` |
| `ctx.primary_image_handle()` | — (`decode*` targets the primary image) |
| `ctx.image_handle(id)` | `HeifFile::parse` → `heifer::decode_item(...)` (low-level) |
| `ctx.top_level_image_ids()` / `number_of_top_level_images()` | `heifer::decode_all(&bytes)` (`decode_all_srgb_rgba8`, or `HeifFile::top_level_image_ids()`) |
| `lib_heif.decode(&handle, ColorSpace::Rgb(_), None)` | `decode` / `decode_rgba8` / `decode_srgb_rgba8` / `decode_reader_srgb_rgba8` |
| `handle.width()` / `height()` / `has_alpha_channel()` | `heifer::read_info(&bytes)` / `read_info_reader(reader)` (no pixel decode) |
| `handle.thumbnail_ids()` / `handle.thumbnail(id)` | `decode_thumbnail(&bytes)` (smallest supported item; `Error::Unsupported` if JPEG-only) / `HeifFile::referencing_items(id, b"thmb")` + `decode_item` |
| `check_file_type(&bytes)` / `FileTypeResult` | `heifer::check_file_type(&bytes)` / `heifer::FileTypeResult` |
| `image.planes()` / `.interleaved` / `stride` | `image.data` (interleaved RGBA), `to_rgba8()`, `into_rgb8()` |
| `handle.metadata_block_ids(...)` / `handle.metadata(id)` | `heifer::read_metadata(&bytes)` → `.exif` / `.xmp` / `.icc_profile` / `.iptc` |
| `handle.color_profile_raw()` / `handle.color_profile_nclx()` | `read_metadata()?.icc_profile` / `HeifFile::item_properties` (`ColorInfo::Nclx`) |
| `image.scale(w, h, None)` | `decode_preview_rgba8` / `decode_reader_preview_rgba8` (bounded memory, or resize with `image`) |
| `HeifContext::new()` + `encode_image(...)` | `heifer::encode*(&image, &EncodeOptions)`, `encode_rgb8`, `encode_rgba8`, `encode_bgr8`, `encode_bgra8`, `encode_gray8` |
| `RgbChroma::C444` / `EncoderQuality::Lossless` | `EncodeFormat::Ycbcr444` / `EncodeFormat::Lossless` with `EncodeOptions::with_format` |
| `EncodingOptions` / `EncoderQuality` | `EncodeOptions::new().with_quality(q).with_max_threads(n)` |
| `DecodingOptions::set_max_decoding_threads` | `Options::new().with_max_threads(n).with_max_pixels(p)` |
| `integration::image::register_all_decoding_hooks()` | `heifer::image_crate::register_image_decoder_hooks()` |
| `Image` (planar, `Channel`s) | `heifer::Image` (interleaved RGBA, `u16`/`u8`) |

## Behavioural differences

- **Transformations are always applied.** `heifer::decode` applies the crop, rotation and
  mirror stored in the file, and there is no "ignore transformations" switch (libheif's
  `DecodingOptions::set_ignore_transformations`). If you need the untransformed pixels,
  decode the item directly with the low-level API.
- **Colour space is explicit.** `heifer::decode` returns the pixels in the file's own
  colour space. Call `heifer::decode_srgb` / `decode_srgb_rgba8` / `decode_reader_srgb_rgba8`
  to convert to sRGB (this is where matrix/TRC RGB, LUT-based RGB and grey ICC profiles, `nclx`
  and HEVC/AV1 VUI are applied, and PQ/HLG images are tone-mapped to sRGB; CMYK/Lab ICC profiles
  return `Error::Unsupported` unless `Options::with_fallback_to_coded_color(true)` is set, while
  `heifer::decode_hdr` keeps linear HDR light). libheif converts to sRGB by default, so if you
  relied on that, use the `_srgb*` calls (or `PreviewOptions` which defaults to `to_srgb = true`).
- **Always RGB(A), never planar.** There is no `ColorSpace::YCbCr` output and no `RgbChroma`
  variant; you get interleaved RGBA (or RGB via `to_rgb8` / `into_rgb8`). Conversion to RGB is
  done for you.
- **`u16` samples by default.** `decode` keeps the coded precision in `u16`; use
  `decode_rgba8` / `decode_srgb_rgba8` for 8-bit output. `bit_depth` tells you what is
  meaningful.
- **No stride.** Rows are packed contiguously; `width * 4` samples per row.
- **Sequences: main track plus alpha auxiliary tracks.** `heifer::read_sequence` replaces
  `has_sequence` (`Some` when there is one) and gives the size, the track ID and each frame's
  duration in seconds (no `sequence_timescale` to divide by). `decode_sequence` iterates over the
  frames in display order (attaching any `auxl` alpha sequence track), and
  `decode_sequence_frame` decodes one. On sequence-only files without a `meta` box,
  still-image functions return `Error::Unsupported` pointing to the sequence API. On multi-layer
  Apple MOV/HEVC tracks (such as `hevc_alpha.mov` or MV-HEVC), the high-level sequence facade
  decodes the base layer opaque; full multi-view decoding lives in `heifer-hevc-dec`. Sequences
  are encoded with `encode_sequence` and `encode_sequence_to_size`. Thumbnail tracks are not
  exposed, so there is no `track_ids` list.

## What you give up

`heifer` targets still images and image sequences coded with HEVC or decoded from AV1. If your
project needs any of the following, keep `libheif` (or pair `heifer` with a dedicated pure-Rust
crate):

| Capability | `libheif` | `heifer` | Verdict |
|---|---|---|---|
| HEIC / HEVC (8–12 bit, alpha, grids, overlays, transforms) | ✓ | ✓ | ready |
| AVIF (AV1) decoding (8–12 bit, intra/inter, film grain, QM, `.avis`) | ✓ | ✓ (`avif` feature) | ready |
| AVIF encoding | ✓ | ✓ (`avif-encoder` feature) | ready |
| VVC (`vvc1`), AVC (`avci`), JPEG-in-HEIF, JPEG 2000 / HTJ2K | ✓ | — | out of scope; different codecs (`decode_thumbnail*` skips `jpeg` thumbnails when an HEVC/AV1 thumbnail exists, and returns `Error::Unsupported` if only `jpeg` thumbnails exist) |
| Apple + ISO 21496-1 HDR gain maps | ✓ | ✓ | ready (decode + encode) |
| EXIF / XMP / ICC / IPTC | ✓ | ✓ | ready (read + write) |
| Multiple top-level images (burst, collection, dynamic HEIF) | ✓ | ✓ (`decode_all`) | ready |
| Uncompressed (ISO/IEC 23001-17) | ✓ | ✓ (`unci` as primary and auxiliary images) | ready for the supported layouts |
| 15/16-bit extended precision tools | ✓ | ✓ | ready |
| Image sequences (tracks, bursts, animations, MP4 with HEVC, `.avis`) | ✓ | ✓ (`read_sequence`, `decode_sequence`, `encode_sequence*`) | ready: P and B frames, TMVP, `auxl` alpha tracks, long-term references, display order |
| Depth maps, non-alpha auxiliary images | ✓ | ✓ (`auxiliary_images`, `decode_auxiliary`) | ready |
| Region annotations / masks | ✓ | ✓ (`read_regions`, `add_region_item`) | ready |
| Streaming / network `Reader` | ✓ | ✓ (`decode_reader*`, `Read + Seek`) | ready: only the needed items are read |
| Runtime codec plugins | ✓ | — | by design (pure Rust, wasm, no `unsafe`) |
| RGB (`A2B0`/`A2B1`, `lut8`/`lut16`/`lutAtoB`) & grey ICC profiles | ✓ | ✓ | ready (CMYK/Lab input unsupported) |
| ICC output tables (`B2A`) / soft proofing | ✓ | — | not needed to decode |
| PQ / HLG transfer functions | ✓ (HDR) | ✓ (`decode_hdr` for linear light; `decode_srgb*` tone-maps to sRGB) | ready |

If something in this table blocks you, that is worth an issue — it tells us what to build
next.

## Migration checklist

1. `cargo remove libheif-rs libheif-sys` / `cargo add heifer`.
2. Replace `HeifContext::read_from_file` + `primary_image_handle` + `decode` with one
   `std::fs::read` + `heifer::decode` (or `decode_srgb` if you expected sRGB, or `decode_all`
   if the file may hold several images).
3. Replace `planes()` / `stride` access with `image.data` / `to_rgba8()` / `to_rgb8()`.
4. Replace metadata block walks with `heifer::read_metadata`.
5. Replace `encode_image` + `Encoder` with `heifer::encode*`.
6. Replace `integration::image::register_all_decoding_hooks()` with
   `heifer::image_crate::register_image_decoder_hooks()`.
7. Map `HeifError` to `heifer::Error` at your API boundary.
8. Run your test suite; only files with the unsupported features above should change.
9. Check `cargo tree` for the missing `libheif-sys` and (optionally) build for
   `wasm32-unknown-unknown`.

If step 8 fails unexpectedly, that is a bug or a missing feature: please open an issue with
the file's characteristics (not the file itself).
