//! WebAssembly half of the `heifer-js` npm package (see `index.js`).

#![forbid(unsafe_code)]

use wasm_bindgen::prelude::*;

fn base_options() -> heifer::Options {
    heifer::Options::new()
        .with_max_threads(1)
        .with_fallback_to_coded_color(true)
}

/// A decoded RGBA image.
#[wasm_bindgen]
pub struct Decoded {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    rgba: Vec<u8>,
}

#[wasm_bindgen]
impl Decoded {
    /// Moves out the RGBA pixels and frees the image.
    pub fn into_rgba(self) -> Vec<u8> {
        self.rgba
    }
}

impl From<heifer::Image<u8>> for Decoded {
    fn from(image: heifer::Image<u8>) -> Self {
        Self {
            width: image.width,
            height: image.height,
            rgba: image.data,
        }
    }
}

/// Container header summary without decoded pixel payloads.
#[wasm_bindgen]
pub struct ImageInfo {
    /// Display width in pixels (after transforms).
    pub width: u32,
    /// Display height in pixels (after transforms).
    pub height: u32,
    /// Coded bit depth per component.
    pub bit_depth: u8,
    /// Whether the image carries an alpha plane.
    pub has_alpha: bool,
    /// Whether the file contains a still primary image (`pitm`).
    pub has_primary_image: bool,
    /// Whether the file contains an image sequence track (`moov`/`trak`).
    pub has_sequence: bool,
    kind: &'static str,
    major_brand: String,
    item_type: String,
}

#[wasm_bindgen]
impl ImageInfo {
    /// Container kind: `"heic"`, `"heif"`, `"avif"`, or `"sequence"`.
    pub fn kind(&self) -> String {
        self.kind.to_owned()
    }

    /// Four-character major brand (`ftyp`), e.g. `"heic"`.
    pub fn major_brand(&self) -> String {
        self.major_brand.clone()
    }

    /// Primary item or sequence coding type, e.g. `"hvc1"`, `"grid"`, or `"av01"`.
    pub fn item_type(&self) -> String {
        self.item_type.clone()
    }
}

/// Extracted metadata and parsed EXIF summary.
#[wasm_bindgen]
pub struct Metadata {
    /// Whether the EXIF payload indicates a GPS IFD (`0x8825`).
    pub has_gps: bool,
    orientation: Option<u16>,
    make: Option<String>,
    model: Option<String>,
    software: Option<String>,
    date_time: Option<String>,
    exif: Option<Vec<u8>>,
    xmp: Option<Vec<u8>>,
    iptc: Option<Vec<u8>>,
    icc_profile: Option<Vec<u8>>,
}

#[wasm_bindgen]
impl Metadata {
    /// EXIF orientation (`1..=8`), if present.
    pub fn orientation(&self) -> Option<u16> {
        self.orientation
    }

    /// Camera manufacturer, if present.
    pub fn make(&self) -> Option<String> {
        self.make.clone()
    }

    /// Camera model, if present.
    pub fn model(&self) -> Option<String> {
        self.model.clone()
    }

    /// Software tag, if present.
    pub fn software(&self) -> Option<String> {
        self.software.clone()
    }

    /// Capture date/time (`DateTimeOriginal` or `DateTime`), if present.
    pub fn date_time(&self) -> Option<String> {
        self.date_time.clone()
    }

    /// Moves out the raw EXIF TIFF payload.
    pub fn take_exif(&mut self) -> Option<Vec<u8>> {
        self.exif.take()
    }

    /// Moves out the raw XMP XML payload.
    pub fn take_xmp(&mut self) -> Option<Vec<u8>> {
        self.xmp.take()
    }

    /// Moves out the raw IPTC-IIM payload.
    pub fn take_iptc(&mut self) -> Option<Vec<u8>> {
        self.iptc.take()
    }

    /// Moves out the raw ICC profile bytes.
    pub fn take_icc_profile(&mut self) -> Option<Vec<u8>> {
        self.icc_profile.take()
    }
}

/// Reads container dimensions, bit depth, alpha presence, and format without decoding pixels.
#[wasm_bindgen]
pub fn read_info(bytes: &[u8]) -> Result<ImageInfo, JsError> {
    let info = heifer::read_info(bytes)?;
    let kind = match info.kind {
        heifer::FileKind::Heic => "heic",
        heifer::FileKind::Heif => "heif",
        heifer::FileKind::Avif => "avif",
        heifer::FileKind::Sequence => "sequence",
        _ => "heif",
    };
    Ok(ImageInfo {
        width: info.width,
        height: info.height,
        bit_depth: info.bit_depth,
        has_alpha: info.has_alpha,
        has_primary_image: info.has_primary_image,
        has_sequence: info.has_sequence,
        kind,
        major_brand: info.major_brand.to_string(),
        item_type: info.item_type.to_string(),
    })
}

/// Decodes the primary image of a HEIC/HEIF file to 8-bit sRGB RGBA.
#[wasm_bindgen]
pub fn decode(bytes: &[u8]) -> Result<Decoded, JsError> {
    Ok(heifer::decode_srgb_rgba8(bytes, &base_options())?.into())
}

/// Decodes every top-level image of a HEIC/HEIF file to 8-bit sRGB RGBA.
#[wasm_bindgen]
pub fn decode_all(bytes: &[u8]) -> Result<Vec<Decoded>, JsError> {
    let images = heifer::decode_all_srgb_rgba8(bytes, &base_options())?;
    Ok(images.into_iter().map(Decoded::from).collect())
}

/// Decodes the primary image of a HEIC/HEIF file to 8-bit Display P3 RGBA.
#[wasm_bindgen]
pub fn decode_display_p3(bytes: &[u8]) -> Result<Decoded, JsError> {
    Ok(heifer::decode_display_p3_rgba8(bytes, &base_options())?.into())
}

/// Decodes a bounded-memory preview fitting inside `max_width × max_height` (in sRGB RGBA8).
#[wasm_bindgen]
pub fn decode_preview(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_canvas_pixels: Option<f64>,
) -> Result<Decoded, JsError> {
    let mut opts =
        heifer::PreviewOptions::new(max_width, max_height).with_decode_options(base_options());
    if let Some(px) = max_canvas_pixels {
        if !px.is_finite() || px < 0.0 {
            return Err(JsError::new(
                "maxCanvasPixels must be a non-negative finite number",
            ));
        }
        opts = opts.with_max_canvas_pixels(px as u64);
    }
    Ok(heifer::decode_preview_rgba8(bytes, &opts)?.into())
}

/// Decodes a rectangular region of interest `(x, y, width, height)` in post-transform display
/// coordinates (in sRGB RGBA8), decoding only intersecting grid tiles when possible.
#[wasm_bindgen]
pub fn decode_region(
    bytes: &[u8],
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> Result<Decoded, JsError> {
    let region = heifer::Region::new(x, y, width, height);
    Ok(heifer::decode_region_srgb_rgba8(bytes, region, &base_options())?.into())
}

/// Reads EXIF, XMP, IPTC, ICC profile, and common camera summary tags without decoding pixels.
#[wasm_bindgen]
pub fn read_metadata(bytes: &[u8]) -> Result<Metadata, JsError> {
    let md = heifer::read_metadata(bytes)?;
    let (orientation, make, model, software, date_time, has_gps) = match md.exif_fields() {
        Some(e) => (
            e.orientation(),
            e.make().map(str::to_owned),
            e.model().map(str::to_owned),
            e.software().map(str::to_owned),
            e.date_time().map(str::to_owned),
            e.has_gps(),
        ),
        None => (None, None, None, None, None, false),
    };
    let iptc = match md.iptc {
        Some(v) => Some(v),
        None => heifer::read_iptc(bytes)?,
    };
    Ok(Metadata {
        has_gps,
        orientation,
        make,
        model,
        software,
        date_time,
        exif: md.exif,
        xmp: md.xmp,
        iptc,
        icc_profile: md.icc_profile,
    })
}

/// Losslessly strips GPS location tags from the primary image's EXIF without re-encoding pixels.
#[wasm_bindgen]
pub fn strip_gps(bytes: &[u8]) -> Result<Vec<u8>, JsError> {
    let patch = heifer::MetadataPatch::new().with_strip_gps(true);
    Ok(heifer::remux_metadata(bytes, &patch)?)
}

fn parse_action<'a>(
    mode: u8,
    payload: &'a Option<Vec<u8>>,
    label: &str,
) -> Result<heifer::MetadataAction<'a>, JsError> {
    match mode {
        0 => Ok(heifer::MetadataAction::Keep),
        1 => payload
            .as_deref()
            .map(heifer::MetadataAction::Replace)
            .ok_or_else(|| JsError::new(&format!("missing replacement bytes for {label}"))),
        2 => Ok(heifer::MetadataAction::Remove),
        _ => Err(JsError::new(&format!(
            "invalid metadata action mode for {label}"
        ))),
    }
}

/// Losslessly edits or removes EXIF, XMP, and IPTC metadata without re-encoding pixels.
///
/// Modes: `0` = keep, `1` = replace, `2` = remove.
#[allow(clippy::too_many_arguments)]
#[wasm_bindgen]
pub fn remux_metadata(
    bytes: &[u8],
    exif_mode: u8,
    exif_bytes: Option<Vec<u8>>,
    xmp_mode: u8,
    xmp_bytes: Option<Vec<u8>>,
    iptc_mode: u8,
    iptc_bytes: Option<Vec<u8>>,
    strip_gps: bool,
) -> Result<Vec<u8>, JsError> {
    let exif = parse_action(exif_mode, &exif_bytes, "exif")?;
    let xmp = parse_action(xmp_mode, &xmp_bytes, "xmp")?;
    let iptc = parse_action(iptc_mode, &iptc_bytes, "iptc")?;
    let patch = heifer::MetadataPatch::new()
        .with_exif(exif)
        .with_xmp(xmp)
        .with_iptc(iptc)
        .with_strip_gps(strip_gps);
    Ok(heifer::remux_metadata(bytes, &patch)?)
}
