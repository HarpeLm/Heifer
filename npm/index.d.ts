export interface DecodedImage {
  width: number;
  height: number;
  /** RGBA pixels in sRGB, 4 bytes per pixel, row by row. */
  data: Uint8ClampedArray<ArrayBuffer>;
}

/**
 * Decodes the main picture of a HEIC/HEIF file, already rotated and cropped.
 * Rejects with an `Error` if the file is damaged or not supported.
 */
export function decode(bytes: Uint8Array | ArrayBuffer): Promise<DecodedImage>;
