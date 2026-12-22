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
