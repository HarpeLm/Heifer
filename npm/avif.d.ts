export interface AvifImageData {
  width: number;
  height: number;
  /** 8-bit RGBA pixels, 4 bytes per pixel, row-major. */
  data: Uint8ClampedArray | Uint8Array;
}

/** Options with the names of `@jsquash/avif`; other `@jsquash/avif` options are accepted and ignored. */
export interface AvifEncodeOptions {
  /** 0 (smallest files) to 100 (best quality). Default 50. heifer's scale is not libavif's: compare file sizes. */
  quality?: number;
  /** 0 (slowest, smallest) to 10 (fastest): 0–2 slow, 3–5 medium, 6–10 fast. Default 6 (fast: about 1.4 s for 12 MP). */
  speed?: number;
  /** Chroma subsampling: 1 is 4:2:0 (default), 2 is 4:2:2, 3 is 4:4:4. */
  subsample?: 1 | 2 | 3;
  /** Lossless RGB: decoding gives back every pixel exactly, alpha included. Default false. */
  lossless?: boolean;
  /** Only 8 is supported. */
  bitDepth?: 8;
  [option: string]: unknown;
}

/**
 * Encodes RGBA pixels (an `ImageData`, or `{ data, width, height }`) to an AVIF file, with the call
 * of `@jsquash/avif`'s `encode`. Alpha is kept when any pixel is not opaque.
 */
export function encode(data: AvifImageData, options?: AvifEncodeOptions): Promise<ArrayBuffer>;
export default encode;
