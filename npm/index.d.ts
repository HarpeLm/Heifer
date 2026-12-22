export type BytesInput = Uint8Array | ArrayBuffer;

export interface DecodedImage {
  width: number;
  height: number;
  /** RGBA pixels in sRGB (or Display P3 for `decodeDisplayP3`), 4 bytes per pixel, row-major. */
  data: Uint8ClampedArray<ArrayBuffer>;
}

export type ContainerKind = "heic" | "heif" | "avif" | "sequence";

export interface ImageInfo {
  width: number;
  height: number;
  bitDepth: number;
  hasAlpha: boolean;
  kind: ContainerKind;
  majorBrand: string;
  itemType: string;
  hasPrimaryImage: boolean;
  hasSequence: boolean;
}

export interface PreviewOptions {
  /** Maximum width in pixels (default: 1024). */
  maxWidth?: number;
  /** Maximum height in pixels (default: 1024). */
  maxHeight?: number;
  /** Optional cap on total canvas pixels for very large grids (default: 2^28). */
  maxCanvasPixels?: number;
}

export interface Region {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface ImageMetadata {
  hasGps: boolean;
  orientation?: number;
  make?: string;
  model?: string;
  software?: string;
  dateTime?: string;
  /** Raw EXIF TIFF payload (starting with `II*\0` or `MM\0*`), if present. */
  exif?: Uint8Array;
  /** XMP packet decoded as UTF-8 XML, if present. */
  xmp?: string;
  /** Raw XMP packet bytes, if present. */
  xmpBytes?: Uint8Array;
  /** Raw IPTC-IIM block, if present. */
  iptc?: Uint8Array;
  /** Embedded ICC colour profile bytes, if present. */
  iccProfile?: Uint8Array;
}

export interface MetadataPatch {
  /** `undefined` keeps existing EXIF, `null` removes it, `BytesInput` replaces it with raw TIFF bytes. */
  exif?: BytesInput | null;
  /** `undefined` keeps existing XMP, `null` removes it, `string` or `BytesInput` replaces it. */
  xmp?: string | BytesInput | null;
  /** `undefined` keeps existing IPTC, `null` removes it, `BytesInput` replaces it. */
  iptc?: BytesInput | null;
  /** When `true` and `exif` is kept (`undefined`), strips GPS tags (`0x8825`) in-place without touching camera MakerNotes. */
  stripGps?: boolean;
}

/**
 * Reads container dimensions, bit depth, alpha presence, and format without decoding pixels.
 */
export function readInfo(bytes: BytesInput): Promise<ImageInfo>;

/**
 * Decodes the main picture of a HEIC/HEIF file to 8-bit sRGB RGBA, already rotated and cropped.
 * Rejects with an `Error` if the file is damaged or not supported.
 */
export function decode(bytes: BytesInput): Promise<DecodedImage>;

/**
 * Decodes every top-level image of a HEIC/HEIF file (bursts, collections, Apple dynamic HEIF)
 * to 8-bit sRGB RGBA, skipping thumbnails, tiles and auxiliary planes. Most files yield one image.
 * All images are held in memory together; rejects if they exceed the pixel budget.
 */
export function decodeAll(bytes: BytesInput): Promise<DecodedImage[]>;

/**
 * Decodes the main picture of a HEIC/HEIF file to 8-bit Display P3 RGBA, already rotated and cropped.
 */
export function decodeDisplayP3(bytes: BytesInput): Promise<DecodedImage>;

/**
 * Decodes a bounded-memory thumbnail/preview fitting within `maxWidth × maxHeight`.
 * Skips unvisited tiles on grid photos (48–200 MP) so WASM heap usage stays small.
 */
export function decodePreview(
  bytes: BytesInput,
  options?: PreviewOptions,
): Promise<DecodedImage>;
export function decodePreview(
  bytes: BytesInput,
  maxWidth: number,
  maxHeight?: number,
): Promise<DecodedImage>;

/**
 * Decodes a rectangular region of interest `(x, y, width, height)` in display coordinates.
 * On grid photos, only intersecting tiles are decoded.
 */
export function decodeRegion(bytes: BytesInput, region: Region): Promise<DecodedImage>;

/**
 * Reads EXIF, XMP, IPTC, ICC profile, and common camera summary tags without decoding pixels.
 */
export function readMetadata(bytes: BytesInput): Promise<ImageMetadata>;

/**
 * Losslessly removes GPS location tags from EXIF metadata without re-encoding pixel bitstreams.
 */
export function stripGps(bytes: BytesInput): Promise<Uint8Array>;

/**
 * Losslessly edits or removes EXIF, XMP, and IPTC metadata without re-encoding pixel bitstreams.
 */
export function remuxMetadata(bytes: BytesInput, patch?: MetadataPatch): Promise<Uint8Array>;
