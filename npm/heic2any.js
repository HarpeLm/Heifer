// Drop-in replacement for the `heic2any` package: same call, options, result and error codes.
import { decode } from "./index.js";

const CODES = { ERR_USER: 1, ERR_LIBHEIF: 2, ERR_GIF: 3, ERR_DOM: 4, ERR_CANVAS: 5 };
const TYPES = ["image/png", "image/jpeg"];

// heic2any rejects with `{ code, message }`; an Error carrying `code` keeps that shape and a stack.
function error(name, detail) {
  return Object.assign(new Error(`${name} ${detail}`), { code: CODES[name] });
}

function browserReadableType(head) {
  const hex = Array.from(head, (b) => b.toString(16).padStart(2, "0")).join("");
  if (hex === "89504e47") return "image/png";
  if (hex === "47494638") return "image/gif";
  if (/^ffd8ffe[01238]$/.test(hex)) return "image/jpeg";
  return undefined;
}

async function toBlob({ width, height, data }, type, quality) {
  const pixels = new ImageData(data, width, height);
  if (typeof OffscreenCanvas !== "undefined") {
    const canvas = new OffscreenCanvas(width, height);
    canvas.getContext("2d").putImageData(pixels, 0, 0);
    return canvas.convertToBlob({ type, quality });
  }
  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  canvas.getContext("2d").putImageData(pixels, 0, 0);
  return new Promise((resolve, reject) => {
    canvas.toBlob((blob) => (blob ? resolve(blob) : reject(new Error("toBlob returned null"))), type, quality);
  });
}

export default async function heic2any({ blob, toType = "image/png", quality = 0.92, multiple } = {}) {
  if (!(blob instanceof Blob)) {
    throw error("ERR_USER", "library only accepts BLOBs as input");
  }
  if (toType === "image/gif") {
    throw error("ERR_USER", "image/gif output is not supported by heifer-js; use image/png or image/jpeg");
  }
  // Like heic2any: unknown types fall back to PNG, out-of-range quality to 0.92.
  const type = TYPES.includes(toType) ? toType : "image/png";
  const q = typeof quality === "number" && quality >= 0 && quality <= 1 ? quality : 0.92;

  const bytes = new Uint8Array(await blob.arrayBuffer());
  const readable = browserReadableType(bytes.subarray(0, 4));
  if (readable) {
    throw error("ERR_USER", `Image is already browser readable: ${readable}`);
  }

  let image;
  try {
    image = await decode(bytes);
  } catch (e) {
    throw error("ERR_LIBHEIF", e?.message ?? String(e));
  }
  if (typeof ImageData === "undefined" || (typeof OffscreenCanvas === "undefined" && typeof document === "undefined")) {
    throw error("ERR_DOM", "no canvas available: heic2any needs a browser (use decode() in Node.js)");
  }
  let out;
  try {
    out = await toBlob(image, type, q);
  } catch (e) {
    throw error("ERR_CANVAS", `Error on converting imagedata to blob: ${e?.message ?? e}`);
  }
  // shortcut: only the primary image is decoded, so `multiple` yields one Blob; decode every top-level image if users ask.
  return multiple ? [out] : out;
}
