import init, {
  decode as wasmDecode,
  decode_all as wasmDecodeAll,
  decode_display_p3 as wasmDecodeDisplayP3,
  decode_preview as wasmDecodePreview,
  decode_region as wasmDecodeRegion,
  read_info as wasmReadInfo,
  read_metadata as wasmReadMetadata,
  remux_metadata as wasmRemuxMetadata,
  strip_gps as wasmStripGps,
} from "./pkg/heifer_npm.js";
import wasm from "./pkg/wasm.js";

// The wasm is inlined (gzip, then base64): it loads the same way in Node, browsers and bundlers.
function load() {
  const gzip = Uint8Array.from(atob(wasm), (c) => c.charCodeAt(0));
  const body = new Blob([gzip]).stream().pipeThrough(new DecompressionStream("gzip"));
  const headers = { "content-type": "application/wasm" };
  return init({ module_or_path: new Response(body, { headers }) });
}

let ready;
const textDecoder = new TextDecoder();
const textEncoder = new TextEncoder();

function ensureBytes(input) {
  if (input instanceof Uint8Array) {
    return input;
  }
  if (input instanceof ArrayBuffer) {
    return new Uint8Array(input);
  }
  if (ArrayBuffer.isView(input)) {
    return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
  }
  throw new TypeError("Expected Uint8Array or ArrayBuffer");
}

function toDecodedImage(image) {
  const { width, height } = image;
  return { width, height, data: new Uint8ClampedArray(image.into_rgba().buffer) };
}

function encodeAction(value, allowString) {
  if (value === undefined) {
    return [0, undefined];
  }
  if (value === null) {
    return [2, undefined];
  }
  if (allowString && typeof value === "string") {
    return [1, textEncoder.encode(value)];
  }
  return [1, ensureBytes(value)];
}

export async function readInfo(bytes) {
  await (ready ??= load());
  const info = wasmReadInfo(ensureBytes(bytes));
  try {
    return {
      width: info.width,
      height: info.height,
      bitDepth: info.bit_depth,
      hasAlpha: info.has_alpha,
      kind: info.kind(),
      majorBrand: info.major_brand(),
      itemType: info.item_type(),
      hasPrimaryImage: info.has_primary_image,
      hasSequence: info.has_sequence,
    };
  } finally {
    info.free();
  }
}

export async function decode(bytes) {
  await (ready ??= load());
  return toDecodedImage(wasmDecode(ensureBytes(bytes)));
}

export async function decodeAll(bytes) {
  await (ready ??= load());
  return wasmDecodeAll(ensureBytes(bytes)).map(toDecodedImage);
}

export async function decodeDisplayP3(bytes) {
  await (ready ??= load());
  return toDecodedImage(wasmDecodeDisplayP3(ensureBytes(bytes)));
}

export async function decodePreview(bytes, maxWidthOrOptions, maxHeight) {
  await (ready ??= load());
  let maxW = 1024;
  let maxH = 1024;
  let maxCanvasPixels;
  if (typeof maxWidthOrOptions === "number") {
    maxW = maxWidthOrOptions;
    maxH = typeof maxHeight === "number" ? maxHeight : maxWidthOrOptions;
  } else if (maxWidthOrOptions && typeof maxWidthOrOptions === "object") {
    if (maxWidthOrOptions.maxWidth !== undefined) {
      maxW = maxWidthOrOptions.maxWidth;
    }
    if (maxWidthOrOptions.maxHeight !== undefined) {
      maxH = maxWidthOrOptions.maxHeight;
    }
    if (maxWidthOrOptions.maxCanvasPixels !== undefined) {
      maxCanvasPixels = maxWidthOrOptions.maxCanvasPixels;
    }
  }
  return toDecodedImage(wasmDecodePreview(ensureBytes(bytes), maxW, maxH, maxCanvasPixels));
}

export async function decodeRegion(bytes, region) {
  await (ready ??= load());
  if (!region || typeof region !== "object") {
    throw new TypeError("Expected a region object { x, y, width, height }");
  }
  const { x = 0, y = 0, width, height } = region;
  return toDecodedImage(wasmDecodeRegion(ensureBytes(bytes), x, y, width, height));
}

export async function readMetadata(bytes) {
  await (ready ??= load());
  const meta = wasmReadMetadata(ensureBytes(bytes));
  try {
    const xmpBytes = meta.take_xmp();
    let xmp;
    if (xmpBytes) {
      xmp = textDecoder.decode(xmpBytes);
    }
    return {
      hasGps: meta.has_gps,
      orientation: meta.orientation(),
      make: meta.make(),
      model: meta.model(),
      software: meta.software(),
      dateTime: meta.date_time(),
      exif: meta.take_exif(),
      xmp,
      xmpBytes,
      iptc: meta.take_iptc(),
      iccProfile: meta.take_icc_profile(),
    };
  } finally {
    meta.free();
  }
}

export async function stripGps(bytes) {
  await (ready ??= load());
  return wasmStripGps(ensureBytes(bytes));
}

export async function remuxMetadata(bytes, patch = {}) {
  await (ready ??= load());
  const [exifMode, exifBytes] = encodeAction(patch?.exif, false);
  const [xmpMode, xmpBytes] = encodeAction(patch?.xmp, true);
  const [iptcMode, iptcBytes] = encodeAction(patch?.iptc, false);
  return wasmRemuxMetadata(
    ensureBytes(bytes),
    exifMode,
    exifBytes,
    xmpMode,
    xmpBytes,
    iptcMode,
    iptcBytes,
    Boolean(patch?.stripGps),
  );
}
