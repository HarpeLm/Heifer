//! WebAssembly AVIF encoder of the `heifer-js` npm package (see `avif.js`).

#![forbid(unsafe_code)]

use heifer::{EncodeCodec, EncodeFormat, EncodeOptions, EncodeSpeed};
use wasm_bindgen::prelude::*;

/// Encodes 8-bit RGBA pixels to an AVIF file.
///
/// `speed`: 0 slow, 1 medium, 2 fast. `format`: 0 4:2:0, 1 4:2:2, 2 4:4:4, 3 lossless.
#[wasm_bindgen]
pub fn encode_avif(
    rgba: &[u8],
    width: u32,
    height: u32,
    quality: u8,
    speed: u8,
    format: u8,
) -> Result<Vec<u8>, JsError> {
    let speed = match speed {
        0 => EncodeSpeed::Slow,
        1 => EncodeSpeed::Medium,
        _ => EncodeSpeed::Fast,
    };
    let format = match format {
        1 => EncodeFormat::Ycbcr422,
        2 => EncodeFormat::Ycbcr444,
        3 => EncodeFormat::Lossless,
        _ => EncodeFormat::Ycbcr420,
    };
    let options = EncodeOptions::new()
        .with_codec(EncodeCodec::Av1)
        .with_quality(quality.min(100))
        .with_speed(speed)
        .with_format(format)
        .with_max_threads(1);
    heifer::encode_rgba8(width, height, rgba, &options).map_err(|e| JsError::new(&e.to_string()))
}
