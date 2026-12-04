# @harpelm/heifer

Decode HEIC/HEIF photos (iPhone and others) in the browser and in Node.js.
[heifer](https://github.com/HarpeLm/Heifer), in safe Rust, compiled to WebAssembly: no libheif.

```sh
npm install @harpelm/heifer
```

```js
import { decode } from "@harpelm/heifer";

const { width, height, data } = await decode(bytes); // Uint8Array or ArrayBuffer
```

`data` holds RGBA pixels in sRGB, rotated and cropped as the file asks. To show them:

```js
const { width, height, data } = await decode(await file.arrayBuffer());
canvas.width = width;
canvas.height = height;
canvas.getContext("2d").putImageData(new ImageData(data, width, height), 0, 0);
```

- About 280 KB gzipped. The WebAssembly is inside the JavaScript, so bundlers need no setup.
- Decoding blocks its thread, for about 0.2 s on a 12-megapixel photo: call it from a Web Worker.
- A page with a Content Security Policy needs `'wasm-unsafe-eval'` in `script-src`.
- Needs WebAssembly SIMD: Chrome 96, Firefox 113, Safari 16.4, Node.js 20 or later.
- AVIF is not included: browsers already read it.

MIT or Apache-2.0.
