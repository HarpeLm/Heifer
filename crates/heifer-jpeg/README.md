# heifer-jpeg

Pure-Rust JPEG decoder and encoder for heifer, without C, `libjpeg`, `unsafe` code or third-party
dependencies.

The decoder gives the pixels of libjpeg-turbo with its default settings: the accurate integer
transform ("islow") and the interpolation of chroma ("fancy upsampling"). It reads:

- baseline, extended sequential and progressive files with 8 bits per sample, their scans in any
  legal order, with or without restart markers;
- gray, YCbCr, RGB, CMYK and YCCK images, with every sampling ratio;
- EXIF, XMP and extended XMP data, ICC profiles, IPTC records and the density of JFIF.

It uses every core (`max_threads` limits them), with the same pixels and errors on any number of
them, and has limits on pixels, memory and work for hostile files. It does not read arithmetic,
lossless or hierarchical coding, nor 12-bit samples.

A truncated file is an error, not an image with a gray end: only the end marker may be missing. The
orientation of the EXIF data is reported, and never applied. CMYK images become RGBA without a
profile.

## Decoding

```rust,no_run
let bytes = std::fs::read("photo.jpg")?;
let image = heifer_jpeg::decode(&bytes)?; // Image<u16>, of 8 bits
let rgba = heifer_jpeg::decode_rgba8(&bytes)?; // Image<u8>
let samples = heifer_jpeg::decode_samples(&bytes)?; // Gray, RGB or CMYK
let metadata = heifer_jpeg::read_metadata(&bytes)?;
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

The `abbreviated` module is for `heifer-tiff`, whose JPEG strips and tiles share their tables.
