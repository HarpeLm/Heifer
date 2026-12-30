# heifer-js

Decode, preview, crop, inspect, and strip metadata from HEIC/HEIF photos (iPhone and others) in
the browser and in Node.js. Powered by [heifer](https://github.com/memsafe-codecs/Heifer), written in
100% safe Rust and compiled to WebAssembly: no `libheif`, no native addons.

```sh
npm install heifer-js
```

## Decode

```js
import { decode, decodeDisplayP3, decodePreview, decodeRegion } from "heifer-js";

// Full image in sRGB RGBA (8-bit, rotated and cropped)
const { width, height, data } = await decode(bytes); // Uint8Array or ArrayBuffer

// Wide-gamut Display P3 RGBA
const p3 = await decodeDisplayP3(bytes);

// Bounded-memory thumbnail (skips out-of-crop/unused tiles on 48–200 MP grids)
const thumb = await decodePreview(bytes, { maxWidth: 800, maxHeight: 800 });

// Crop a region of interest on large grids without decoding the full canvas
const tile = await decodeRegion(bytes, { x: 512, y: 512, width: 512, height: 512 });
```

```js
const { width, height, data } = await decode(await file.arrayBuffer());
canvas.width = width;
canvas.height = height;
canvas.getContext("2d").putImageData(new ImageData(data, width, height), 0, 0);
```

## Replace heic-decode

`heifer-js/heic-decode` has the API of the `heic-decode` package: `decode({ buffer })` resolves to
`{ width, height, data }` with RGBA pixels in a `Uint8ClampedArray`, and `decode.all({ buffer })`
resolves to every top-level image as `{ width, height, decode() }` plus a no-op `dispose()`.
Both `import` and `require` work. To migrate, change only the import:

```js
// const decode = require("heic-decode");
import decode from "heifer-js/heic-decode";

const { width, height, data } = await decode({ buffer });
const images = await decode.all({ buffer });
```

As in `heic-decode`, the input must be a HEIC/HEIF buffer (a non-HEIC buffer rejects with
`TypeError`). For AVIF or WebP files, use `decode(bytes)` from `heifer-js`. `decode.all` decodes
all images at once and holds them in memory; files whose images together exceed heifer's pixel
budget reject.

## Replace heic2any

`heifer-js/heic2any` takes the same options as the `heic2any` package and returns the same `Blob`
and error codes (`e.code`: 1 bad input or already a JPEG/PNG/GIF, 2 decode error, 4 no DOM,
5 canvas error). To migrate, change only the import:

```js
// import heic2any from "heic2any";
import heic2any from "heifer-js/heic2any";

const jpeg = await heic2any({ blob: file, toType: "image/jpeg", quality: 0.9 });
```

Browser only, like the original (it encodes with a canvas). Differences: `toType: "image/gif"`
rejects, and `multiple: true` returns the primary image only, as a one-element array.

## Replace heic-to

`heifer-js/heic-to` has the two functions of the `heic-to` package, with the same options. To
migrate, change only the import (`heic-to`, `heic-to/csp` or `heic-to/next`):

```js
// import { heicTo, isHeic } from "heic-to";
import { heicTo, isHeic } from "heifer-js/heic-to";

if (await isHeic(file)) {
  const jpeg = await heicTo({ blob: file, type: "image/jpeg", quality: 0.5 });
  const bitmap = await heicTo({ blob: file, type: "bitmap", options: { resizeWidth: 800 } });
}
```

Differences: colours are converted to sRGB, where `heic-to` ignores the colour profile, so remove
any Display P3 correction you apply to its output. Decoding runs on the calling thread instead of
a worker of its own; the module also works inside a Web Worker.

## Encode AVIF

`heifer-js/avif` takes the call of `@jsquash/avif`'s `encode`: RGBA pixels (an `ImageData`, or
`{ data, width, height }`) in, an `ArrayBuffer` out. To migrate, change the import:

```js
// import { encode } from "@jsquash/avif";
import { encode } from "heifer-js/avif";

const avif = await encode(ctx.getImageData(0, 0, width, height), { quality: 60 });
```

Options use `@jsquash/avif`'s names: `quality` (0–100, default 50), `speed` (0–10, default 6),
`subsample` (1 4:2:0, 2 4:2:2, 3 4:4:4) and `lossless`; the others are ignored. heifer's quality
scale is not libavif's, so compare file sizes rather than reusing the number. Only 8-bit input
is supported. Encoding runs on one thread: about 1.4 s for a 12 MP photo at the default speed
(`speed` 0–5 compresses better, but is about ten times slower).

## Inspect & lossless metadata editing (no pixel re-encode)

```js
import { readInfo, readMetadata, remuxMetadata, stripGps } from "heifer-js";

// Dimensions, bit depth, alpha, container kind without decoding pixels
const info = await readInfo(bytes);

// EXIF summary (`make`, `model`, `dateTime`, `orientation`, `hasGps`) + raw EXIF/XMP/IPTC/ICC
const meta = await readMetadata(bytes);

// Remove GPS location tags in-place without touching image pixels or MakerNotes
const cleanBytes = await stripGps(bytes);

// Or update/remove EXIF, XMP, IPTC losslessly (`null` removes, `undefined` keeps)
const edited = await remuxMetadata(bytes, { xmp: null, stripGps: true });
```

## Notes

- About 450 KB gzipped (the AVIF encoder, `heifer-js/avif`, is a separate 390 KB, downloaded only
  when imported). WebAssembly is inlined inside the JS module, so bundlers need no setup.
- Decoding blocks its thread (~0.2 s on a 12 MP photo): call it from a Web Worker for interactive UIs.
- A page with a Content Security Policy needs `'wasm-unsafe-eval'` in `script-src`.
- Requires WebAssembly SIMD: Chrome 96+, Firefox 113+, Safari 16.4+, Node.js 20+.
- AVIF pixel decoding is omitted to keep the bundle small (browsers already decode AVIF natively);
  `readInfo`, `readMetadata`, `stripGps`, and `remuxMetadata` work on both HEIC and AVIF containers.

MIT or Apache-2.0.
