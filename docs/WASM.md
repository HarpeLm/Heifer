# Browser WebAssembly Guide

Heifer is `#![forbid(unsafe_code)]` with zero C dependencies, so it compiles directly to
`wasm32-unknown-unknown`. A decode-only build for the browser (`default-features = false`,
`features = ["heic"]`) typically weighs **~212 KB gzipped** with `opt-level = "s"` + `wasm-opt -Os`.

> Prefer `opt-level = "s"` over `"z"` for Chromium/V8: in real measurements, `"z"` saves ~7 KB
> gzipped at the cost of ~1.5× slower photo decoding.

## 1. `Cargo.toml`

Create a small standalone `cdylib` wrapper crate for `wasm-bindgen`:

```toml
[package]
name = "heifer-web"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]

[dependencies]
# Decode-only (no encoder). Add "avif" to also decode .avif files.
heifer = { version = "0.12", default-features = false, features = ["heic"] }
wasm-bindgen = "0.2"

[profile.release]
opt-level = "s"
lto = true
codegen-units = 1
panic = "abort"
```

## 2. `src/lib.rs`

Use a single thread (`wasm32-unknown-unknown` without atomics cannot spawn worker threads),
enable a memory cap via [`Options::with_max_memory_bytes`](../crates/heifer/src/lib.rs), and use
`decode_preview_rgba8` so 48 MP / 200 MP grid photos decode directly into a canvas-sized buffer
without allocating the full-resolution image:

```rust
#![forbid(unsafe_code)]

use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub struct DecodedImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

#[wasm_bindgen]
impl DecodedImage {
    #[wasm_bindgen(getter)]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[wasm_bindgen(getter)]
    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn take_rgba(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.rgba)
    }
}

#[wasm_bindgen]
pub fn decode_heic_preview(
    bytes: &[u8],
    max_edge: u32,
    max_memory_bytes: u32,
) -> Result<DecodedImage, JsError> {
    let decode = heifer::Options::new()
        .with_max_threads(1)
        .with_max_memory_bytes(u64::from(max_memory_bytes));
    let options = heifer::PreviewOptions::new(max_edge, max_edge).with_decode_options(decode);
    let image = heifer::decode_preview_rgba8(bytes, &options)
        .map_err(|e| JsError::new(&e.to_string()))?;
    Ok(DecodedImage {
        width: image.width,
        height: image.height,
        rgba: image.data,
    })
}
```

## 3. Build

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli

cargo build --release --locked --target wasm32-unknown-unknown
wasm-bindgen --target web --no-typescript --out-dir pkg \
  target/wasm32-unknown-unknown/release/heifer_web.wasm
wasm-opt -Os -o pkg/heifer_web_bg.wasm pkg/heifer_web_bg.wasm
```

## 4. Browser usage (ideally inside a Web Worker)

```js
import init, { decode_heic_preview } from "./pkg/heifer_web.js";

await init();

export function renderHeicToCanvas(bytes, canvas, maxEdge = 2048) {
  // 128 MiB conservative pixel-buffer cap
  const decoded = decode_heic_preview(bytes, maxEdge, 128 * 1024 * 1024);
  const rgba = decoded.take_rgba();
  canvas.width = decoded.width;
  canvas.height = decoded.height;
  decoded.free();

  const ctx = canvas.getContext("2d");
  ctx.putImageData(new ImageData(new Uint8ClampedArray(rgba), canvas.width, canvas.height), 0, 0);
}
```

For a complete interactive example (including drag-and-drop and Web Worker setup), see the
[`demo/`](../demo) app.
