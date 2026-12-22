# heifer-tiff

Pure-Rust TIFF decoder and encoder for heifer, without C, `libtiff`, `unsafe` code or third-party
dependencies.

The decoder reads classic TIFF 6.0 and BigTIFF, in little- or big-endian byte order:

- uncompressed, PackBits, LZW, Deflate, Zstandard, LZMA, WebP, CCITT fax (RLE, Group 3 and
  Group 4) and JPEG strips and tiles, with baseline or progressive JPEG in its present and its old
  form;
- chunky and planar configuration, fill orders 1 and 2, predictors 2 (horizontal) and 3
  (floating point);
- unsigned integers of 1 to 16, 24, 32 and 64 bits, signed ones of 8 to 64 bits, and
  floating-point samples of 16, 32 and 64 bits;
- grayscale (including white-is-zero), palette, transparency masks, RGB, CMYK, CIELab and YCbCr
  with any subsampling, each with straight or premultiplied alpha;
- any number of other channels, such as the bands of satellite images;
- ICC profiles, XMP packets, EXIF and GPS data, orientation, resolution and texts;
- multiple pages (`page_count`, `decode_page`, `decode_all`), with limits on pixels and memory;
- one region at a time, from any `Read + Seek`, for files larger than the memory;
- errors instead of panics on malformed files.

The encoder writes classic TIFF and BigTIFF, in little- or big-endian byte order:

- grayscale or RGB, with alpha and any number of other channels, in integers of 8 to 64 bits,
  signed or not, or in floating point of 32 or 64 bits;
- compressed with none, PackBits, LZW (the default) or Deflate, with optional prediction for LZW
  and Deflate;
- JPEG, for 8-bit gray or RGB, and CCITT fax (RLE, Group 3 and Group 4), for black and white;
- strips (automatic strip height by default) or tiles, the same metadata as the decoder reads, and
  multiple pages with `encode_pages`;
- a few rows at a time, to any `Write + Seek`. Files of more than 4 GiB become BigTIFF ones.

Every codec is written in this repository, in safe Rust. Strips and tiles are shared by all cores
(`max_threads` limits them); the result does not depend on their number.

The public API uses heifer's `Image`, so decoded TIFFs work with the rest of the heifer ecosystem.

## Decoding

```rust
let bytes = std::fs::read("photo.tiff")?;
let image = heifer_tiff::decode(&bytes)?; // Image<u16>, with the bit depth of the file, up to 16
let rgba = image.to_rgba8();
# Ok::<(), Box<dyn std::error::Error>>(())
```

`decode_samples` keeps the channels and the sample type of the file instead of converting them:

```rust
use heifer_tiff::SampleData;

let samples = heifer_tiff::decode_samples(&bytes)?; // `samples.channels` of them per pixel
match samples.data {
    SampleData::U8(values) => {}
    SampleData::I16(values) => {} // elevations, for example
    SampleData::F32(values) => {} // not limited to 0..=1
    _ => {}
}
let profile = heifer_tiff::read_metadata(&bytes)?.icc;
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

`encode_samples` writes every type of `SampleData`, with any number of channels.

## Large files

`Decoder` reads only the strips or tiles that a region needs, and `Encoder` writes them as soon as
their rows are there:

```rust
use heifer_tiff::{Decoder, EncodeOptions, Encoder, Region};

let decoder = Decoder::new(std::fs::File::open("scan.tiff")?)?;
let (width, height) = (decoder.info().width, decoder.info().height);

let mut options = EncodeOptions::default();
options.tile_size = Some((256, 256));
let mut encoder = Encoder::new(std::fs::File::create("tiles.tiff")?, &options);
encoder.start_page(height, &decoder.metadata()?)?;
for y in (0..height).step_by(1024) {
    let height = 1024.min(height - y);
    encoder.write_rows(&decoder.decode_samples(Region { x: 0, y, width, height })?)?;
}
encoder.finish()?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

The limits of `Options` are then those of each region.

## Metadata

`read_metadata` gives what `options.metadata` takes, so a conversion loses nothing:

```rust
use heifer_tiff::{EncodeOptions, Resolution, encode, read_metadata};

let mut options = EncodeOptions::default();
options.metadata = read_metadata(&bytes)?;
options.metadata.resolution = Some(Resolution::from_dpi(300));
options.metadata.artist = Some("Someone".into());
let tiff = encode(&image, &options)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

`exif` has the form of the EXIF data of HEIC and JPEG files, so it can come from them and go to
them. The orientation is written, not applied: after turning the pixels, set it to
`Orientation::TopLeft`.

## Limitations

- The decoder does not support JBIG, LogLuv, ThunderScan, NeXT, lossless JPEG or JPEG 2000 data,
  the L*a*b* of colour faxes, complex samples, or YCbCr that is both subsampled and planar or
  predicted.
- ICC profiles are read, not applied. CMYK is converted without its profile.
- The encoder does not write Zstandard, LZMA or WebP data, nor palette, CMYK or CIELab images. JPEG
  data have one chroma sample for 2x2 pixels, and Group 3 data have no two-dimensional codes.
- Compressed strips and tiles are read and decoded whole, even for a small region: a page that is a
  single compressed strip has to fit in memory.

Part of the plan to replace the `image` crate with heifer-native codecs. See
[`docs/PROJECT.md`](../../docs/PROJECT.md).
