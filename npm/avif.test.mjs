// Run scripts/build-npm.sh first. heifer-js does not decode AVIF pixels, so the output is checked
// through its container header (readInfo).
import assert from "node:assert/strict";
import test from "node:test";
import { readInfo } from "heifer-js";
import encodeDefault, { encode } from "heifer-js/avif";

function gradient(width, height, alpha = 255) {
  const data = new Uint8ClampedArray(width * height * 4);
  for (let y = 0; y < height; y++) {
    for (let x = 0; x < width; x++) {
      const i = (y * width + x) * 4;
      data.set([(x * 255) / width, (y * 255) / height, 128, alpha], i);
    }
  }
  return { width, height, data };
}

test("encodes RGBA to an AVIF file with the call of @jsquash/avif", async () => {
  assert.equal(encodeDefault, encode);
  const avif = await encode(gradient(64, 48));
  assert.ok(avif instanceof ArrayBuffer);
  const info = await readInfo(avif);
  assert.equal(info.kind, "avif");
  assert.equal(info.width, 64);
  assert.equal(info.height, 48);
  assert.equal(info.hasAlpha, false);
});

test("keeps alpha, and quality, speed, subsample and lossless change the output", async () => {
  const translucent = await readInfo(await encode(gradient(32, 32, 100)));
  assert.equal(translucent.hasAlpha, true);

  const image = gradient(96, 64);
  const low = await encode(image, { quality: 10 });
  const high = await encode(image, { quality: 95 });
  assert.ok(low.byteLength < high.byteLength, "lower quality gives a smaller file");
  const lossless = await encode(image, { lossless: true });
  assert.ok(lossless.byteLength > high.byteLength, "lossless is the largest");
  for (const options of [{ speed: 0 }, { speed: 10 }, { subsample: 2 }, { subsample: 3 }, { tune: 1 }]) {
    assert.equal((await readInfo(await encode(image, options))).kind, "avif");
  }
});

test("rejects input it cannot encode", async () => {
  await assert.rejects(encode({ width: 2, height: 2, data: new Uint8ClampedArray(15) }), RangeError);
  await assert.rejects(encode({ width: 0, height: 2, data: new Uint8ClampedArray(0) }), TypeError);
  await assert.rejects(encode({ width: 2, height: 2, data: new Uint16Array(16) }), TypeError);
  await assert.rejects(encode(gradient(2, 2), { bitDepth: 10 }), RangeError);
  await assert.rejects(encode(gradient(2, 2), { subsample: 0 }), RangeError);
  assert.equal((await readInfo(await encode(gradient(3, 3)))).width, 3, "still works afterwards");
});
