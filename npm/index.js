import init, { decode as decodeHeic } from "./pkg/heifer_npm.js";
import wasm from "./pkg/wasm.js";

// The wasm is inlined (gzip, then base64): it loads the same way in Node, browsers and bundlers.
function load() {
  const gzip = Uint8Array.from(atob(wasm), (c) => c.charCodeAt(0));
  const body = new Blob([gzip]).stream().pipeThrough(new DecompressionStream("gzip"));
  const headers = { "content-type": "application/wasm" };
  return init({ module_or_path: new Response(body, { headers }) });
}

let ready;

export async function decode(bytes) {
  await (ready ??= load());
  const image = decodeHeic(new Uint8Array(bytes));
  const { width, height } = image;
  return { width, height, data: new Uint8ClampedArray(image.into_rgba().buffer) };
}
