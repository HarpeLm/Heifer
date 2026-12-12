#!/usr/bin/env bash
# Builds the heifer-js npm package in npm/ (publish it with: cd npm && npm publish).
# Requires: rustup target add wasm32-unknown-unknown; cargo install wasm-bindgen-cli --version 0.2.129
set -euo pipefail
cd "$(dirname "$0")/../npm"
RUSTFLAGS="-Ctarget-feature=+simd128" cargo build --release --locked --target wasm32-unknown-unknown
rm -rf pkg
# Without --omit-default-module-path, bundlers look for a .wasm file the package does not have.
wasm-bindgen --target web --no-typescript --omit-default-module-path --out-dir pkg \
  target/wasm32-unknown-unknown/release/heifer_npm.wasm
echo "export default \"$(gzip -9n < pkg/heifer_npm_bg.wasm | base64 | tr -d '\n')\";" > pkg/wasm.js
rm pkg/heifer_npm_bg.wasm
# The AVIF encoder (heifer-js/avif) is a second, separate module.
(cd avif-enc && RUSTFLAGS="-Ctarget-feature=+simd128" cargo build --release --locked --target wasm32-unknown-unknown)
wasm-bindgen --target web --no-typescript --omit-default-module-path --out-dir pkg \
  avif-enc/target/wasm32-unknown-unknown/release/heifer_npm_avif.wasm
echo "export default \"$(gzip -9n < pkg/heifer_npm_avif_bg.wasm | base64 | tr -d '\n')\";" > pkg/avif-wasm.js
rm pkg/heifer_npm_avif_bg.wasm
cp ../LICENSE-* .
