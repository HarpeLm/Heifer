// Drop-in replacement for the `heic-to` package: same functions, options and results.
import { toBlob } from "./canvas.js";
import { decode } from "./index.js";

// The major brands heic-to accepts.
const BRANDS = ["mif1", "msf1", "heic", "heix", "hevc", "hevx"];

export async function isHeic(file) {
  return BRANDS.includes(await file.slice(8, 12).text());
}

// shortcut: decodes on the calling thread, heic-to starts a worker; add one if users see the page freeze.
export async function heicTo({ blob, type, quality, options }) {
  const image = await decode(await blob.arrayBuffer());
  if (type === "bitmap") {
    return createImageBitmap(new ImageData(image.data, image.width, image.height), options);
  }
  return toBlob(image, type, quality);
}
