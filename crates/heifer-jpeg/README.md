# heifer-jpeg

Pure-Rust JPEG decoder and encoder for heifer, without C, `libjpeg`, `unsafe` code or third-party
dependencies.

The decoder gives the pixels of libjpeg-turbo with its default settings: the accurate integer
transform ("islow") and the interpolation of chroma ("fancy upsampling").

## Decoding

```rust,no_run
let bytes = std::fs::read("photo.jpg")?;
let image = heifer_jpeg::decode(&bytes)?; // Image<u16>, of 8 bits
let rgba = heifer_jpeg::decode_rgba8(&bytes)?; // Image<u8>
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Encoding

```rust,no_run
use heifer_jpeg::{EncodeOptions, Image};

let pixels = vec![0u8; 640 * 480 * 4];
let image = Image::new(640, 480, 8, false, pixels);
let mut options = EncodeOptions::default();
options.quality = 85;
std::fs::write("photo.jpg", heifer_jpeg::encode(&image, &options)?)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

`encode` takes RGBA images, and `encode_samples` gray or RGB samples; CMYK is refused. Images can
have up to 65535 pixels per side.

- **Files:** baseline or progressive, with chroma at 4:2:0 (the default), 4:2:2 or 4:4:4, and
  Huffman tables made for the image unless `optimize` is off.
- **Quality:** 1 to 100, on the scale of libjpeg. The coefficients are those of
  `cjpeg -baseline` of libjpeg-turbo: the same conversion of colours, reduction of chroma, transform
  and rounding.
- **Metadata:** density (JFIF), EXIF, XMP, ICC profile and IPTC. An XMP packet too large for a
  segment goes in the extended part. What cannot be written is an error: nothing is dropped in
  silence, except `orientation`, which the EXIF data hold.
- **Alpha:** JPEG has none. It is dropped, and the colours of transparent pixels are written as they
  are. Draw the image on a background before if it needs one.
- **Threads:** all cores by default (`max_threads`). The file does not depend on them.

There are no restart markers, arithmetic coding or trellis quantization.

The `abbreviated` module is for `heifer-tiff`, whose JPEG strips and tiles share their tables.
