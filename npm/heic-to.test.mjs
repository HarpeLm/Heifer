// Run scripts/fetch-fixtures.sh and scripts/build-npm.sh first. Node has no canvas, so fakes record the calls.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { decode } from "heifer-js";
import { heicTo, isHeic } from "heifer-js/heic-to";

const heic = await readFile(new URL("../tests/fixtures/libheif_example.heic", import.meta.url));
const file = new Blob([heic], { type: "image/heic" });

let drawn;
globalThis.ImageData = class {
  constructor(data, width, height) {
    Object.assign(this, { data, width, height });
  }
};
globalThis.OffscreenCanvas = class {
  getContext() {
    return { putImageData: (pixels) => (drawn = pixels) };
  }
  async convertToBlob({ type, quality }) {
    return new Blob([String(quality)], { type });
  }
};
globalThis.createImageBitmap = async (pixels, options) => ({ pixels, options });

test("isHeic reads the major brand", async () => {
  assert.equal(await isHeic(file), true);
  const ftyp = (brand) => new Blob(["\0\0\0\x18ftyp", brand]);
  assert.equal(await isHeic(ftyp("msf1")), true);
  assert.equal(await isHeic(ftyp("avif")), false);
  assert.equal(await isHeic(new Blob([])), false);
});

test("heicTo encodes the decoded pixels with the type and quality asked for", async () => {
  const jpeg = await heicTo({ blob: file, type: "image/jpeg", quality: 0.5 });
  assert.equal(jpeg.type, "image/jpeg");
  assert.equal(await jpeg.text(), "0.5");
  assert.deepEqual(drawn.data, (await decode(heic)).data);
});

test("heicTo returns a bitmap and passes its options on", async () => {
  const options = { imageOrientation: "flipY" };
  const bitmap = await heicTo({ blob: file, type: "bitmap", options });
  assert.equal(bitmap.options, options);
  assert.equal(bitmap.pixels.width, (await decode(heic)).width);
});

test("heicTo rejects a damaged file", async () => {
  await assert.rejects(heicTo({ blob: new Blob([heic.subarray(0, 1000)]), type: "image/png" }));
});
