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

The `abbreviated` module is for `heifer-tiff`, whose JPEG strips and tiles share their tables.
