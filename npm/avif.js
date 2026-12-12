// AVIF encoder with the call of `@jsquash/avif`'s `encode`: `encode(imageData, options)` resolves
// to an ArrayBuffer. Kept in its own wasm so that importing heifer-js does not download it.
import init, { encode_avif as wasmEncodeAvif } from "./pkg/heifer_npm_avif.js";
import wasm from "./pkg/avif-wasm.js";

function load() {
  const gzip = Uint8Array.from(atob(wasm), (c) => c.charCodeAt(0));
  const body = new Blob([gzip]).stream().pipeThrough(new DecompressionStream("gzip"));
  const headers = { "content-type": "application/wasm" };
  return init({ module_or_path: new Response(body, { headers }) });
}

let ready;

// @jsquash/avif's `subsample`: 1 is 4:2:0, 2 is 4:2:2, 3 is 4:4:4.
const FORMATS = { 1: 0, 2: 1, 3: 2 };

export async function encode(data, options = {}) {
  const { width, height } = data ?? {};
  const pixels = data?.data;
  if (!Number.isInteger(width) || !Number.isInteger(height) || width <= 0 || height <= 0) {
    throw new TypeError("Expected ImageData or { data, width, height } with positive integer sizes");
  }
  if (!(pixels instanceof Uint8ClampedArray || pixels instanceof Uint8Array)) {
    throw new TypeError("Expected 8-bit RGBA pixels (Uint8ClampedArray or Uint8Array)");
  }
  if (pixels.length !== width * height * 4) {
    throw new RangeError(`Expected ${width * height * 4} bytes of RGBA, got ${pixels.length}`);
  }
  const { quality = 50, speed = 6, subsample = 1, lossless = false, bitDepth = 8 } = options;
  if (bitDepth !== 8) {
    throw new RangeError("heifer-js/avif encodes 8-bit input only");
  }
  if (!lossless && !(subsample in FORMATS)) {
    throw new RangeError("subsample must be 1 (4:2:0), 2 (4:2:2) or 3 (4:4:4)");
  }
  const format = lossless ? 3 : FORMATS[subsample];
  // @jsquash/avif's speed runs 0 (slowest) to 10 (fastest). Its default, 6, maps to heifer's fast
  // preset: the wasm encoder runs on one thread, and medium takes about 13 s on a 12 MP photo.
  const preset = speed <= 2 ? 0 : speed <= 5 ? 1 : 2;
  const q = Math.round(Math.min(100, Math.max(0, Number(quality))));
  await (ready ??= load());
  const bytes = new Uint8Array(pixels.buffer, pixels.byteOffset, pixels.byteLength);
  const avif = wasmEncodeAvif(bytes, width, height, q, preset, format);
  return avif.buffer.byteLength === avif.byteLength ? avif.buffer : avif.slice().buffer;
}

export default encode;
