# Compatibility and migration notes

Heifer is intended to be a practical HEIC/HEIF and AVIF alternative to `libheif`, not a clone of
every codec that `libheif` can load.

## Where Heifer is a good fit

- HEIC/HEIF files using HEVC, including grids, alpha, depth, HDR gain maps and image sequences;
- AVIF and `.avis` files using AV1, including high bit depth, alpha and sequences;
- applications that need a pure-Rust dependency or a `wasm32-unknown-unknown` build;
- services that need explicit pixel, memory and thread limits for untrusted input;
- lossless metadata edits where pixel bitstreams must not be re-encoded.

## Important differences from `libheif`

| Area | Heifer | Migration consequence |
|---|---|---|
| Native dependencies | Safe Rust, no system library or C toolchain | No `pkg-config`, `vcpkg` or runtime `libheif` installation |
| Pixel output | High-level helpers return packed images, commonly RGBA | Callers do not need to handle a decoder stride in the high-level API |
| Transforms | Rotation, mirror and crop are applied to display coordinates | Region requests use the displayed image geometry |
| Limits | Pixel, memory and thread limits are explicit options | Configure `Options` for uploads and other untrusted files |
| Metadata | EXIF, XMP, ICC and IPTC can be read; selected metadata can be remuxed losslessly | Metadata writing is intentionally narrower than a general metadata editor |
| Codec scope | HEVC and AV1 in HEIF, and WebP and TIFF files (`webp` and `tiff` features) | H.264-in-HEIF, VVC, JPEG and JPEG 2000 items are out of scope |
| Streaming | `Read + Seek` readers are available for the relevant APIs | A non-seekable reader may need buffering or a different integration |

The Rust migration map is in [MIGRATION.md](MIGRATION.md). The JavaScript package also provides
drop-in entry points for the common `heic2any` and `heic-to` browser use cases.

## Compatibility policy

Valid files that Heifer claims to support should return pixels and metadata consistently across
slice, reader, sequential and parallel paths. Unsupported codecs should return an explicit
unsupported error rather than being guessed or silently passed through. A newly observed device
file should become a fixture or regression test when it can be shared safely.

The project does not promise identical encoder output to `libheif`, x265, libaom or rav1e. Encoder
quality and size should be compared for the target workload, while decoder correctness is checked
against conformance streams and reference decoders where available.

## Specific container and HEVC boundaries

- **Limited-range alpha:** Alpha auxiliary planes honour their own signal range (`colr` `nclx`
  `full_range`, else bitstream VUI / AV1 sequence header) identically across single images, grids,
  nested grids, `iden`, `iovl`, regions and previews. Standalone monochrome images and non-alpha
  auxiliary planes keep ignoring `full_range` so they match macOS, `libheif` and `ffmpeg`.
- **Clean apertures (`clap`) vs regions:** A file whose `clap` transform leaves zero pixels (zero
  width/height, fractional rounding to zero, or fully outside the image) is rejected with
  `Error::Invalid("clean aperture leaves no pixels")` across `read_info`, `decode`,
  `decode_reader`, `decode_region`, `decode_preview_rgba8`, `decode_hdr` and `HeifDecoder`. By
  contrast, requesting an out-of-bounds `Region` on a valid image clamps to the image bounds and
  returns an empty image (`0 × 0`), matching `Image::crop`.
- **Partial-tile alpha (`has_alpha`):** `decode_region` reports `has_alpha` for the image as a
  whole (matching `read_info`, `decode` and `Image::crop`), even when the requested region only
  intersects opaque tiles of a grid where another tile carries an alpha auxiliary plane.
- **Contradictory `ispe` and coded dimensions:** When a faulty file declares an `ispe` size that
  disagrees with (for example, transposes) the coded SPS/sequence size, Heifer clamps each axis to
  `min(ispe, coded)` consistently across `read_info`, `decode`, `decode_reader` and
  `decode_region` rather than reading past the decoded frame.
- **JPEG thumbnails in camera HIF files:** `decode_thumbnail*` and `decode_thumbnail_reader*`
  select the smallest decodable `thmb` item (`hvc1`, `av01`, `unci`, `grid`, `iovl` or `iden`).
  Sony and Nikon HIF files that ship HEVC thumbnails alongside a tiny JPEG thumbnail therefore
  decode their smallest HEVC thumbnail. Files whose thumbnails are exclusively `jpeg` items (such
  as Fujifilm HIFs) return `Error::Unsupported`; callers can still decode the full image, use
  `decode_preview_rgba8`, or extract the raw `jpeg` item bytes through `HeifFile`.
- **Sequence-only files (`.heics` / MP4 without `meta`):** `read_info` and `read_info_reader`
  succeed with `has_primary_image = false` and `has_sequence = true`, and frames are read through
  `decode_sequence*` / `decode_sequence_reader*`. Still-image entry points (`decode`,
  `decode_reader`, `decode_preview_rgba8`, etc.) return `Error::Unsupported` pointing to the
  sequence API instead of a raw missing-`meta` container error.
- **Multi-layer Apple tracks (`hevc_alpha.mov`, MV-HEVC):** The low-level `heifer-hevc-dec` crate
  decodes and validates all views of the 9 official MV-HEVC conformance streams. The high-level
  `heifer` sequence facade currently decodes only the base layer (opaque) of multi-layer HEVC
  tracks in MOV/MP4 containers unless an auxiliary `auxl` alpha track is present.
- **Out-of-scope HEVC tools and codecs:** SCC, SHVC, 3D-HEVC, `separate_colour_plane_flag`, AVC
  (`avci`), VVC (`vvc1`), JPEG-in-HEIF and JPEG 2000 remain outside the supported HEIC scope.
