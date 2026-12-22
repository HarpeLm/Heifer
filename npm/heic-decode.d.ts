import type { BytesInput, DecodedImage } from "./index.js";

export interface HeicDecodeInput {
  /** The HEIC/HEIF file bytes, e.g. a `Buffer`, `Uint8Array` or `ArrayBuffer`. */
  buffer: BytesInput;
}

export interface HeicDecodedImage {
  width: number;
  height: number;
  /** Decodes this image to RGBA pixels; all images are decoded eagerly, so this resolves at once. */
  decode(): Promise<DecodedImage>;
}

export interface HeicDecodedImages extends Array<HeicDecodedImage> {
  /** No-op kept for `heic-decode` compatibility: heifer-js frees its decoder state on return. */
  dispose(): void;
}

/**
 * Decodes the main image of a HEIC/HEIF file, like `heic-decode`'s `decode({ buffer })`.
 * Rejects with a `TypeError` if the input is not a HEIC/HEIF buffer, and with an `Error` if the
 * file is damaged.
 */
export declare function decode(options: HeicDecodeInput): Promise<DecodedImage>;

/**
 * Decodes every top-level image of a HEIC/HEIF file, like `heic-decode`'s `decode.all({ buffer })`.
 */
export declare function decodeAll(options: HeicDecodeInput): Promise<HeicDecodedImages>;

export declare namespace decode {
  function all(options: HeicDecodeInput): Promise<HeicDecodedImages>;
}

export default decode;
