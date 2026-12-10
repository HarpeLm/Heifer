export interface Heic2anyOptions {
  /** The HEIC/HEIF file, e.g. a `File` from an `<input type="file">`. */
  blob: Blob;
  /** Output type: `"image/png"` (default) or `"image/jpeg"`; other values fall back to PNG. `"image/gif"` rejects. */
  toType?: string;
  /** JPEG quality between 0 and 1 (default 0.92). */
  quality?: number;
  /** When `true`, resolves with an array. heifer-js decodes the primary image only, so it holds one Blob. */
  multiple?: boolean;
  /** Accepted for compatibility and ignored: GIF output is not supported. */
  gifInterval?: number;
}

/** Rejection value: an `Error` with heic2any's `code` (1 user, 2 decode, 4 no DOM, 5 canvas). */
export interface Heic2anyError extends Error {
  code: number;
}

/**
 * Converts a HEIC/HEIF Blob to a PNG or JPEG Blob in the browser, with the same call, options,
 * result and error codes as the `heic2any` package.
 */
declare function heic2any(options: Heic2anyOptions & { multiple: true }): Promise<Blob[]>;
declare function heic2any(options: Heic2anyOptions): Promise<Blob>;
export default heic2any;
