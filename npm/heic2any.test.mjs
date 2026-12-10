// Run scripts/fetch-fixtures.sh and scripts/build-npm.sh first. Node has no canvas, so a fake one records the call.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { decode } from "heifer-js";
import heic2any from "heifer-js/heic2any";

const heic = await readFile(new URL("../tests/fixtures/libheif_example.heic", import.meta.url));
const file = new Blob([heic], { type: "image/heic" });

let drawn;
function withFakeCanvas() {
  globalThis.ImageData = class {
    constructor(data, width, height) {
      Object.assign(this, { data, width, height });
    }
  };
  globalThis.OffscreenCanvas = class {
    constructor(width, height) {
      Object.assign(this, { width, height });
    }
    getContext() {
      return { putImageData: (pixels) => (drawn = pixels) };
    }
    async convertToBlob({ type, quality }) {
      return new Blob([String(quality)], { type });
    }
  };
}
function withoutCanvas() {
  delete globalThis.ImageData;
  delete globalThis.OffscreenCanvas;
}

test("converts to PNG by default with the decoded pixels", async () => {
  withFakeCanvas();
  const out = await heic2any({ blob: file });
  assert.ok(out instanceof Blob);
  assert.equal(out.type, "image/png");
  const full = await decode(heic);
  assert.equal(drawn.width, full.width);
  assert.equal(drawn.height, full.height);
  assert.deepEqual(drawn.data, full.data);
});

test("JPEG with quality, multiple, and heic2any's fallbacks", async () => {
  withFakeCanvas();
  const jpeg = await heic2any({ blob: file, toType: "image/jpeg", quality: 0.5 });
  assert.equal(jpeg.type, "image/jpeg");
  assert.equal(await jpeg.text(), "0.5");

  const many = await heic2any({ blob: file, toType: "image/jpeg", multiple: true });
  assert.ok(Array.isArray(many) && many.length === 1);
  assert.equal(await many[0].text(), "0.92");

  const odd = await heic2any({ blob: file, toType: "image/webp", quality: 7 });
  assert.equal(odd.type, "image/png");
  assert.equal(await odd.text(), "0.92");
});

test("rejects with heic2any error codes", async () => {
  withFakeCanvas();
  const code = (c) => (e) => e instanceof Error && e.code === c;
  await assert.rejects(heic2any({ blob: heic }), code(1));
  await assert.rejects(heic2any({ blob: file, toType: "image/gif" }), code(1));
  const jpegFile = new Blob([new Uint8Array([0xff, 0xd8, 0xff, 0xe0, 0, 0])]);
  await assert.rejects(heic2any({ blob: jpegFile }), {
    code: 1,
    message: "ERR_USER Image is already browser readable: image/jpeg",
  });
  await assert.rejects(heic2any({ blob: new Blob([heic.subarray(0, 1000)]) }), code(2));
  withoutCanvas();
  await assert.rejects(heic2any({ blob: file }), code(4));
});
