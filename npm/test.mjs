// Run scripts/fetch-fixtures.sh and scripts/build-npm.sh first.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import {
  decode,
  decodeDisplayP3,
  decodePreview,
  decodeRegion,
  readInfo,
  readMetadata,
  remuxMetadata,
  stripGps,
} from "heifer-js";

const heic = await readFile(new URL("../tests/fixtures/libheif_example.heic", import.meta.url));
const gridHeic = await readFile(new URL("../tests/fixtures/grid.heic", import.meta.url));

function makeExifWithGps(makeStr) {
  const makeBytes = new TextEncoder().encode(`${makeStr}\0`);
  const entryCount = 3;
  const ifd0Size = 2 + entryCount * 12 + 4;
  const makeOff = 8 + ifd0Size;
  const gpsIfdOff = makeOff + makeBytes.length;
  const gpsIfdSize = 2 + 12 + 4;
  const buf = new Uint8Array(gpsIfdOff + gpsIfdSize);
  const view = new DataView(buf.buffer);
  buf.set([0x49, 0x49, 0x2a, 0x00], 0); // "II*\0"
  view.setUint32(4, 8, true);
  view.setUint16(8, entryCount, true);

  const writeEntry = (idx, tag, type, count, val) => {
    const at = 10 + idx * 12;
    view.setUint16(at, tag, true);
    view.setUint16(at + 2, type, true);
    view.setUint32(at + 4, count, true);
    view.setUint32(at + 8, val, true);
  };
  writeEntry(0, 0x010f, 2, makeBytes.length, makeOff); // Make
  writeEntry(1, 0x0112, 3, 1, 1); // Orientation
  writeEntry(2, 0x8825, 4, 1, gpsIfdOff); // GPS_IFD
  buf.set(makeBytes, makeOff);

  view.setUint16(gpsIfdOff, 1, true);
  // GPSLatitudeRef = "N\0"
  view.setUint16(gpsIfdOff + 2, 0x0001, true);
  view.setUint16(gpsIfdOff + 4, 2, true);
  view.setUint32(gpsIfdOff + 6, 2, true);
  buf.set([0x4e, 0x00, 0x00, 0x00], gpsIfdOff + 10);
  return buf;
}

test("decodes a photo from a Uint8Array or an ArrayBuffer", async () => {
  const image = await decode(heic);
  assert.ok(image.width > 0 && image.height > 0);
  assert.equal(image.data.length, image.width * image.height * 4);
  assert.ok(new Set(image.data).size > 2, "the picture is not blank");
  assert.deepEqual(await decode(new Uint8Array(heic).buffer), image);
});

test("readInfo returns dimensions and container details without decoding pixels", async () => {
  const info = await readInfo(heic);
  const full = await decode(heic);
  assert.equal(info.width, full.width);
  assert.equal(info.height, full.height);
  assert.equal(info.bitDepth, 8);
  assert.equal(info.hasPrimaryImage, true);
  assert.equal(info.hasSequence, false);
  assert.ok(["heic", "heif", "avif", "sequence"].includes(info.kind));
  assert.equal(info.majorBrand.length, 4);
});

test("decodePreview fits within bounds and preserves proportions", async () => {
  const full = await decode(gridHeic);
  const preview = await decodePreview(gridHeic, { maxWidth: 200, maxHeight: 200 });
  assert.ok(preview.width <= 200 && preview.height <= 200);
  assert.equal(preview.data.length, preview.width * preview.height * 4);

  const shorthand = await decodePreview(gridHeic, 200, 200);
  assert.deepEqual(shorthand, preview);
  assert.ok(preview.width < full.width || preview.height < full.height);
});

test("decodeRegion matches cropped full decode on a grid image", async () => {
  const full = await decode(gridHeic);
  const region = { x: 17, y: 23, width: 140, height: 110 };
  const roi = await decodeRegion(gridHeic, region);
  assert.equal(roi.width, region.width);
  assert.equal(roi.height, region.height);

  for (let row = 0; row < region.height; row++) {
    const srcStart = ((region.y + row) * full.width + region.x) * 4;
    const dstStart = row * region.width * 4;
    assert.deepEqual(
      roi.data.subarray(dstStart, dstStart + region.width * 4),
      full.data.subarray(srcStart, srcStart + region.width * 4),
    );
  }
});

test("decodeDisplayP3 produces RGBA output of the same dimensions", async () => {
  const srgb = await decode(heic);
  const p3 = await decodeDisplayP3(heic);
  assert.equal(p3.width, srgb.width);
  assert.equal(p3.height, srgb.height);
  assert.equal(p3.data.length, srgb.data.length);
});

test("readMetadata, remuxMetadata, and stripGps keep pixels identical", async () => {
  const origPixels = await decode(heic);
  const exif = makeExifWithGps("TestCam");
  const xmp = '<x:xmpmeta xmlns:x="adobe:ns:meta/">SECRET_TAG_123</x:xmpmeta>';

  const withMeta = await remuxMetadata(heic, { exif, xmp });
  assert.deepEqual(await decode(withMeta), origPixels);

  const md1 = await readMetadata(withMeta);
  assert.equal(md1.make, "TestCam");
  assert.equal(md1.hasGps, true);
  assert.equal(md1.xmp, xmp);

  const stripped = await stripGps(withMeta);
  assert.deepEqual(await decode(stripped), origPixels);
  const md2 = await readMetadata(stripped);
  assert.equal(md2.make, "TestCam");
  assert.equal(md2.hasGps, false);
  assert.equal(md2.xmp, xmp);

  const cleared = await remuxMetadata(stripped, { exif: null, xmp: null });
  assert.deepEqual(await decode(cleared), origPixels);
  const md3 = await readMetadata(cleared);
  assert.equal(md3.exif, undefined);
  assert.equal(md3.xmp, undefined);
});

test("a damaged file rejects, and the next one still decodes", async () => {
  // The data of the image end before the middle of this file.
  await assert.rejects(decode(heic.subarray(0, heic.length / 4)), Error);
  await assert.rejects(readInfo(new Uint8Array()), Error);
  assert.ok((await decode(heic)).width > 0);
});
