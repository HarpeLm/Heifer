// Run scripts/fetch-fixtures.sh and scripts/build-npm.sh first.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { decode } from "@harpelm/heifer";

const heic = await readFile(new URL("../tests/fixtures/libheif_example.heic", import.meta.url));

test("decodes a photo from a Uint8Array or an ArrayBuffer", async () => {
  const image = await decode(heic);
  assert.ok(image.width > 0 && image.height > 0);
  assert.equal(image.data.length, image.width * image.height * 4);
  assert.ok(new Set(image.data).size > 2, "the picture is not blank");
  assert.deepEqual(await decode(new Uint8Array(heic).buffer), image);
});

test("a damaged file rejects, and the next one still decodes", async () => {
  await assert.rejects(decode(heic.subarray(0, heic.length / 2)), Error);
  await assert.rejects(decode(new Uint8Array()), Error);
  assert.ok((await decode(heic)).width > 0);
});
