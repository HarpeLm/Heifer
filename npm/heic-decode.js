// Drop-in replacement for the `heic-decode` package: `decode({ buffer })` and
// `decode.all({ buffer })`, with the same result shape and input check.
import { decode as decodeImage, decodeAll as decodeAllImages } from "./index.js";

// The major brands heic-decode accepts (bytes 8..12 of the file).
const BRANDS = ["mif1", "msf1", "heic", "heix", "hevc", "hevx"];

function bytesOf(buffer) {
  if (buffer instanceof Uint8Array) {
    return buffer;
  }
  if (buffer instanceof ArrayBuffer) {
    return new Uint8Array(buffer);
  }
  if (ArrayBuffer.isView(buffer)) {
    return new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength);
  }
  throw new TypeError("input buffer is not a HEIC image");
}

function heicBytes(options) {
  const bytes = bytesOf(options?.buffer);
  const brand =
    bytes.length >= 12 ? String.fromCharCode(...bytes.subarray(8, 12)).replace("\0", " ").trim() : "";
  if (!BRANDS.includes(brand)) {
    throw new TypeError("input buffer is not a HEIC image");
  }
  return bytes;
}

// `heifer-js` decode already returns `{ width, height, data: Uint8ClampedArray }`.
export async function decode(options) {
  return decodeImage(heicBytes(options));
}

export async function decodeAll(options) {
  const images = await decodeAllImages(heicBytes(options));
  const entries = images.map((image) => ({
    width: image.width,
    height: image.height,
    decode: async () => image,
  }));
  // Like heic-decode: disposing is only needed in libheif; heifer-js has already freed its handles.
  Object.defineProperty(entries, "dispose", {
    enumerable: false,
    configurable: false,
    writable: false,
    value: () => {},
  });
  return entries;
}

decode.all = decodeAll;

export default decode;
