/** Whether the file's major brand is one of HEIC/HEIF's. Reads 4 bytes, without decoding. */
export function isHeic(file: Blob): Promise<boolean>;

/**
 * Converts a HEIC/HEIF Blob in the browser or a Web Worker, with the same call and results as the
 * `heic-to` package. Colours are converted to sRGB.
 */
export function heicTo(args: {
  blob: Blob;
  type: "bitmap";
  /** Passed to `createImageBitmap`. */
  options?: ImageBitmapOptions;
  quality?: never;
}): Promise<ImageBitmap>;
export function heicTo(args: {
  blob: Blob;
  /** Output type, e.g. `"image/jpeg"`, `"image/png"` or `"image/webp"` where the browser encodes it. */
  type: `image/${string}`;
  /** JPEG or WebP quality between 0 and 1. */
  quality?: number;
  options?: never;
}): Promise<Blob>;
