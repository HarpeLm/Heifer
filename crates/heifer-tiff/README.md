# heifer-tiff

Pure-Rust TIFF decoder and encoder for heifer, without C, `libtiff` or `unsafe` code.

The decoder reads classic TIFF 6.0 and BigTIFF, in little- or big-endian byte order:

- uncompressed, PackBits, LZW and Deflate strips and tiles;
- chunky and planar configuration, fill orders 1 and 2, horizontal prediction;
- 1/2/4/8/16-bit grayscale (including white-is-zero), palette, transparency masks,
  8/16-bit RGB, grayscale+alpha, RGBA, CMYK and 8-bit 4:4:4 YCbCr;
- multiple pages (`page_count`, `decode_page`, `decode_all`), with limits on pixels and memory;
- errors instead of panics on malformed files.

The encoder writes classic TIFF in little- or big-endian byte order:

- RGB and RGBA images with 8- or 16-bit samples (`Image<u8>` or `Image<u16>`);
- compressed with none, PackBits, LZW (the default) or Deflate, with optional horizontal
  prediction for LZW and Deflate;
- strips (automatic strip height by default), and multiple pages with `encode_pages`.

The public API uses heifer's `Image`, so decoded TIFFs work with the rest of the heifer ecosystem.

## Decoding

```rust
let bytes = std::fs::read("photo.tiff")?;
let image = heifer_tiff::decode(&bytes)?; // Image<u16>, bit_depth is 8 or 16
let rgba = image.to_rgba8();
# Ok::<(), Box<dyn std::error::Error>>(())
```

`read_info` returns the dimensions, pixel format, compression, orientation and page count without
decoding pixels. `decode_rgba8` returns an `Image<u8>` directly. `orient` applies the TIFF
`Orientation` tag to any `Image<S>`.

```rust
let info = heifer_tiff::read_info(&bytes)?;
let image = heifer_tiff::decode(&bytes)?;
let displayed = heifer_tiff::orient(&image, info.orientation);

// Multi-page files:
let pages = heifer_tiff::page_count(&bytes)?;
let second = heifer_tiff::decode_page(&bytes, 1)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Encoding

```rust
use heifer_tiff::{Compression, EncodeOptions, encode};

let mut options = EncodeOptions::default();
options.compression = Compression::Deflate;
let tiff = encode(&rgba_image, &options)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Features

- `deflate` (default): enables Deflate-compressed strips and tiles through `miniz_oxide`.
  Without it, such files return `Error::UnsupportedCompression(8)`, while encoding with
  `Compression::Deflate` returns an error as well.

## Limitations

- The decoder does not support JPEG or CCITT fax compression, subsampled YCbCr (only 4:4:4 is
  read), signed or floating-point samples, predictor 3, CMYK with an extra alpha sample, or
  bit depths other than 1, 2, 4, 8 and 16.
- The encoder writes classic TIFF (not BigTIFF), strips only, and RGB/RGBA samples only. It does
  not write grayscale, palette, CMYK, YCbCr or tiles.

Part of the plan to replace the `image` crate with heifer-native codecs. See
[`docs/PROJECT.md`](../../docs/PROJECT.md).
