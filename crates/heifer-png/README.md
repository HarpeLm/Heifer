# heifer-png

Pure-Rust PNG and APNG decoder and encoder for heifer, without C, `libpng`, `zlib`, `unsafe` code or
third-party dependencies.

The decoder reads every file of the third edition of the PNG specification:

- gray, RGB and palette images of 1 to 16 bits, with an alpha channel or transparent colours,
  interlaced or not;
- animations, whose frames come composed, one after the other, with their delays;
- ICC profiles, CICP and sRGB colour spaces, gamma and chromaticities, HDR levels, EXIF and XMP data,
  texts and resolution;
- limits on pixels and memory, and errors instead of panics on damaged files.

The encoder is lossless:

- gray or RGB images of 8 or 16 bits, with or without alpha, and animations;
- in the smallest of the colour types that keep every sample, down to 1 bit per pixel;
- on four levels, from `Fastest` to `Slow`, with the same metadata as the decoder reads;
- on every core (`max_threads` limits them); the file does not depend on their number.

It does not write interlaced images, which are larger.

## Decoding

```rust,no_run
let bytes = std::fs::read("picture.png")?;
let image = heifer_png::decode(&bytes)?; // Image<u16>, of 8 or 16 bits
let rgba = heifer_png::decode_rgba8(&bytes)?; // Image<u8>
# Ok::<(), Box<dyn std::error::Error>>(())
```

`Animation::new` gives the frames of an animated file, and `decode_samples` the channels of the file.

## Encoding

```rust,no_run
use heifer_png::{EncodeOptions, Image, Speed};

let pixels = vec![0u8; 640 * 480 * 4];
let image = Image::new(640, 480, 8, false, pixels);
let mut options = EncodeOptions::default();
options.speed = Speed::Fast;
std::fs::write("picture.png", heifer_png::encode(&image, &options)?)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

The Deflate code is in [`heifer-deflate`](https://crates.io/crates/heifer-deflate).
