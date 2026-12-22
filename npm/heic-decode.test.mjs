// Run scripts/fetch-fixtures.sh and scripts/build-npm.sh first.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import test from "node:test";
import { decode as decodeImage } from "heifer-js";
import decode from "heifer-js/heic-decode";

const heic = await readFile(new URL("../tests/fixtures/libheif_example.heic", import.meta.url));
const single = await readFile(new URL("../tests/fixtures/single_image.heic", import.meta.url));
const burst = await readFile(new URL("../tests/fixtures/burst.heic", import.meta.url));

test("decode returns the same pixels as heifer-js", async () => {
  const image = await decode({ buffer: heic });
  const direct = await decodeImage(heic);
  assert.equal(image.width, direct.width);
  assert.equal(image.height, direct.height);
  assert.ok(image.data instanceof Uint8ClampedArray);
  assert.deepEqual(image.data, direct.data);
});

test("decode accepts an ArrayBuffer or another view", async () => {
  const direct = await decode({ buffer: heic });
  const fromArrayBuffer = await decode({ buffer: new Uint8Array(heic).buffer });
  const fromDataView = await decode({ buffer: new DataView(new Uint8Array(heic).buffer) });
  assert.deepEqual(fromArrayBuffer.data, direct.data);
  assert.deepEqual(fromDataView.data, direct.data);
});

test("decode.all returns each top-level image and a non-enumerable dispose", async () => {
  const images = await decode.all({ buffer: burst });
  assert.equal(images.length, 4);
  assert.equal(Object.keys(images).includes("dispose"), false);
  assert.equal(typeof images.dispose, "function");
  for (const entry of images) {
    assert.equal(entry.width, 1280);
    assert.equal(entry.height, 720);
    const pixels = await entry.decode();
    assert.equal(pixels.width, 1280);
    assert.equal(pixels.height, 720);
    assert.ok(pixels.data instanceof Uint8ClampedArray);
    assert.equal(pixels.data.length, 1280 * 720 * 4);
  }
  images.dispose();
});

test("decode.all returns one entry for a single-image file", async () => {
  const images = await decode.all({ buffer: single });
  assert.equal(images.length, 1);
  assert.deepEqual((await images[0].decode()).data, (await decode({ buffer: single })).data);
});

test("decode rejects input that is not a HEIC/HEIF buffer", async () => {
  const notHeic = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0]);
  const expected = { name: "TypeError", message: "input buffer is not a HEIC image" };
  await assert.rejects(decode({ buffer: notHeic }), expected);
  await assert.rejects(decode.all({ buffer: notHeic }), expected);
  await assert.rejects(decode({ buffer: new Uint8Array(4) }), expected);
  await assert.rejects(decode({}), { name: "TypeError" });
});

test("decode rejects a damaged file", async () => {
  await assert.rejects(decode({ buffer: heic.subarray(0, 1000) }));
  await assert.rejects(decode.all({ buffer: heic.subarray(0, 1000) }));
});

test("require('heifer-js/heic-decode') works in CommonJS", async () => {
  const require = createRequire(import.meta.url);
  const required = require("heifer-js/heic-decode");
  assert.equal(typeof required, "function");
  assert.equal(typeof required.all, "function");
  const direct = await decode({ buffer: heic });
  assert.deepEqual((await required({ buffer: heic })).data, direct.data);
  const images = await required.all({ buffer: burst });
  assert.equal(images.length, 4);
  assert.equal(typeof images.dispose, "function");
});
