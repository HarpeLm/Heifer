// node bench.mjs <out_dir> <file.heic>...: decodes each file with heifer-js (from ../../npm, built
// with scripts/build-npm.sh), heic-decode and libheif-js, and prints file, decoder, median ms, size.
import { createRequire } from "node:module";
import { readFileSync, writeFileSync, mkdirSync } from "node:fs";
import { basename } from "node:path";
import * as heifer from "../../npm/index.js";
const require = createRequire(import.meta.url);
const heicDecode = require("heic-decode");
const libheifAsm = require("libheif-js");

async function viaLibheif(lib, buffer) {
  await lib.ready;
  const decoder = new lib.HeifDecoder();
  const images = decoder.decode(buffer);
  try {
    const image = images[0];
    const width = image.get_width(), height = image.get_height();
    const data = await new Promise((ok, fail) =>
      image.display({ data: new Uint8ClampedArray(width * height * 4), width, height }, (d) => (d ? ok(d.data) : fail(new Error("display failed")))));
    return { width, height, data };
  } finally {
    for (const i of images) i.free();
    decoder.decoder.delete();
  }
}
const decoders = {
  "heifer-js": (b) => heifer.decode(b),
  "heic-decode": (b) => heicDecode({ buffer: b }),
  "libheif-js (asm.js)": (b) => viaLibheif(libheifAsm, b),
};
const [out, ...files] = process.argv.slice(2);
mkdirSync(out, { recursive: true });
for (const f of files) {
  const bytes = new Uint8Array(readFileSync(f));
  for (const [name, dec] of Object.entries(decoders)) {
    const runs = name.includes("asm") ? 3 : 5;
    try {
      let img = await dec(bytes.slice());
      const t = [];
      for (let i = 0; i < runs; i++) {
        const s = performance.now();
        img = await dec(bytes.slice());
        t.push(performance.now() - s);
      }
      t.sort((a, b) => a - b);
      const tag = name.split(" ")[0];
      writeFileSync(`${out}/${basename(f)}.${tag}.rgba`, img.data);
      console.log([basename(f), name, t[t.length >> 1].toFixed(1), `${img.width}x${img.height}`].join("\t"));
    } catch (e) {
      console.log([basename(f), name, "ERR", String(e.message || e).slice(0, 80)].join("\t"));
    }
  }
}
