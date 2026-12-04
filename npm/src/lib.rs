//! WebAssembly half of the `@harpelm/heifer` npm package (see `index.js`).

#![forbid(unsafe_code)]

use wasm_bindgen::prelude::*;

/// A decoded image.
#[wasm_bindgen]
pub struct Decoded {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    rgba: Vec<u8>,
}

#[wasm_bindgen]
impl Decoded {
    /// Moves out the RGBA pixels and frees the image.
    pub fn into_rgba(self) -> Vec<u8> {
        self.rgba
    }
}

/// Decodes the primary image of a HEIC file to 8-bit sRGB.
#[wasm_bindgen]
pub fn decode(bytes: &[u8]) -> Result<Decoded, JsError> {
    let options = heifer::Options::new().with_max_threads(1);
    let image = match heifer::decode_srgb_rgba8(bytes, &options) {
        // A colour profile heifer cannot convert: keep the file's own colours.
        Err(heifer::Error::Unsupported(_)) => heifer::decode_rgba8(bytes, &options),
        result => result,
    }?;
    Ok(Decoded {
        width: image.width,
        height: image.height,
        rgba: image.data,
    })
}
