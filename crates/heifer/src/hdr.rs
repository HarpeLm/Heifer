//! HDR photos with a gain map, or a PQ/HLG transfer.
//!
//! Recent iPhones store a normal (SDR) image plus a *gain map*: a small grayscale auxiliary
//! image (`urn:com:apple:photo:2020:aux:hdrgainmap`) telling how much brighter each area may be
//! shown on an HDR screen. The maximum boost, the *headroom*, comes from the EXIF MakerNote.
//! This module follows Apple's published method ("Applying Apple HDR effect to your photos"):
//!
//! `hdr = sdr × (1 + (headroom − 1) × gain)`, in linear light, where 1.0 is SDR white.
//!
//! Two details follow Apple's own decoder (ImageIO) rather than that document, so that the result
//! matches what Apple devices show: gain map samples are linearized with a 2.2 gamma (the
//! document says Rec.709), and the headroom is limited as told in [`APPLE_MAX_HEADROOM`].
//! On nine iPhone photos, heifer then matches the HDR decoding of macOS 27 within 0.3%.
//!
//! Files with an ISO 21496-1 gain map (`tmap` item) are decoded by the `iso21496` submodule instead.
//!
//! Files whose `nclx` transfer characteristics are PQ (16) or HLG (18) hold an HDR signal instead
//! of an SDR one. [`decode_hdr`] linearises them with SMPTE ST 2084 or the BT.2100 HLG OOTF, on a
//! scale where 1.0 is the BT.2408 reference white of 203 cd/m²: a PQ signal reaches
//! `10000 / 203` and HLG `1000 / 203`. No tone mapping is applied:
//! [`decode_srgb`](crate::decode_srgb) gives a tone-mapped SDR image instead.

mod iso21496;

#[cfg(any(feature = "heic-encoder", feature = "avif-encoder"))]
pub(crate) use iso21496::payload as tmap_payload;

use std::sync::{Mutex, PoisonError};

use crate::canvas::{each, lock};
use crate::control::ControlExt as _;
use heifer_isobmff::boxes::Property;
use heifer_isobmff::{HeifFile, ItemId};

use crate::{
    DecodeControl, Error, Exif, Options, Region, Sample, decode_item_controlled,
    decode_region_item, format, item_info, metadata::apple_headroom,
};

/// Auxiliary type of Apple HDR gain maps.
pub const APPLE_GAIN_MAP: &str = "urn:com:apple:photo:2020:aux:hdrgainmap";

/// Headroom limit applied by Apple's decoder (ImageIO) when decoding to HDR.
///
/// With this limit, heifer also stops at 4 as ImageIO does for older photos, whose headroom comes
/// from the MakerNote, when tag 48 of it is above 0.
pub const APPLE_MAX_HEADROOM: f32 = 8.0;

/// BT.2408 reference white for HDR, in cd/m²: the linear value 1.0 of [`HdrImage`].
pub(crate) const REFERENCE_WHITE: f32 = 203.0;

/// Peak luminance of the PQ (SMPTE ST 2084) signal, in cd/m².
const PQ_PEAK: f32 = 10_000.0;

/// Nominal peak luminance of the HLG reference OOTF, in cd/m².
pub(crate) const HLG_PEAK: f32 = 1_000.0;

/// The transfer function of the base image.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Transfer {
    /// sRGB or Rec.709: 1.0 is SDR white. This is also the fallback when the file has no
    /// `nclx` colour information, as before HDR transfers were read.
    Sdr,
    /// SMPTE ST 2084, up to 10 000 cd/m².
    Pq,
    /// BT.2100 HLG with the reference 1 000 cd/m² OOTF.
    Hlg,
}

impl Transfer {
    /// The transfer of an `nclx` transfer characteristic code point.
    pub(super) fn from_nclx(transfer: Option<u16>) -> Self {
        match transfer {
            Some(16) => Self::Pq,
            Some(18) => Self::Hlg,
            _ => Self::Sdr,
        }
    }

    /// The ratio of the transfer's peak to SDR white.
    fn headroom(self) -> f32 {
        match self {
            Self::Sdr => 1.0,
            Self::Pq => PQ_PEAK / REFERENCE_WHITE,
            Self::Hlg => HLG_PEAK / REFERENCE_WHITE,
        }
    }
}

/// Linearises coded samples with a transfer function, on a scale where 1.0 is SDR white.
pub(super) struct Linearizer {
    transfer: Transfer,
    /// The light of each sample value, much cheaper than a power per sample. For HLG, that of the
    /// scene.
    lut: Vec<f32>,
}

impl Linearizer {
    pub(super) fn new(transfer: Transfer, max: u16) -> Self {
        let light = match transfer {
            Transfer::Sdr => srgb_to_linear,
            Transfer::Pq => pq_to_linear,
            Transfer::Hlg => hlg_to_scene,
        };
        let lut = (0..=max)
            .map(|v| light(f32::from(v) / f32::from(max)))
            .collect();
        Self { transfer, lut }
    }

    /// The linear RGB value of one coded pixel.
    pub(super) fn apply(&self, rgb: [u16; 3]) -> [f32; 3] {
        let light = rgb.map(|v| self.lut[usize::from(v).min(self.lut.len() - 1)]);
        match self.transfer {
            Transfer::Sdr | Transfer::Pq => light,
            Transfer::Hlg => hlg_scene_to_linear(light),
        }
    }
}

/// SMPTE ST 2084 (PQ) to linear light, on the SDR-white scale.
fn pq_to_linear(value: f32) -> f32 {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 4096.0 * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 2392.0 / 4096.0 * 32.0;
    let value = value.clamp(0.0, 1.0).powf(1.0 / M2);
    let numerator = (value - C1).max(0.0);
    let denominator = C2 - C3 * value;
    (numerator / denominator).powf(1.0 / M1) * (PQ_PEAK / REFERENCE_WHITE)
}

/// The inverse OETF of BT.2100 HLG: the light of the scene.
fn hlg_to_scene(value: f32) -> f32 {
    const A: f32 = 0.178_832_77;
    const B: f32 = 0.284_668_92;
    const C: f32 = 0.559_910_7;
    let value = value.clamp(0.0, 1.0);
    if value <= 0.5 {
        value * value / 3.0
    } else {
        (((value - C) / A).exp() + B) / 12.0
    }
}

/// The light of an HLG scene to linear light, on the SDR-white scale: the 1 000 cd/m² reference
/// OOTF with BT.2020 luma.
fn hlg_scene_to_linear(scene: [f32; 3]) -> [f32; 3] {
    let luma = 0.2627 * scene[0] + 0.6780 * scene[1] + 0.0593 * scene[2];
    let scale = luma.powf(0.2) * (HLG_PEAK / REFERENCE_WHITE);
    scene.map(|value| value * scale)
}

/// Where position `p` of `out` falls among the `size` samples of a gain map: the samples on each
/// side, and how close it is to the second.
fn between(p: u32, out: u32, size: u32) -> (u32, u32, f32) {
    let position =
        ((p as f32 + 0.5) * size as f32 / out as f32 - 0.5).clamp(0.0, (size - 1) as f32);
    let first = (position as u32).min(size - 1);
    (first, (first + 1).min(size - 1), position - first as f32)
}

/// Bilinear interpolation in the samples `at` a column and a row.
fn bilinear(
    at: impl Fn(u32, u32) -> f32,
    (x0, x1, fx): (u32, u32, f32),
    (y0, y1, fy): (u32, u32, f32),
) -> f32 {
    let top = at(x0, y0) * (1.0 - fx) + at(x1, y0) * fx;
    let bottom = at(x0, y1) * (1.0 - fx) + at(x1, y1) * fx;
    top * (1.0 - fy) + bottom * fy
}

/// Linear RGB data whose rows are given by `row`, on several threads.
fn linear_rows(
    (width, height): (u32, u32),
    threads: usize,
    row: impl Fn(u32, &mut [f32]) -> Result<(), Error> + Sync,
) -> Result<Vec<f32>, Error> {
    const ROWS: usize = 32;
    let stride = width as usize * 3;
    let mut data = vec![0.0; stride * height as usize];
    let bands = Mutex::new(data.chunks_mut(stride * ROWS).enumerate());
    let result = Mutex::new(Ok(()));
    // Tests and fuzzing use small pictures, and must reach the threads.
    let per_thread = if cfg!(any(test, fuzzing)) { 1 } else { 1 << 18 };
    let threads = threads.min(stride * height as usize / per_thread).max(1);
    each((height as usize).div_ceil(ROWS), threads, |_| {
        let Some((i, rows)) = lock(&bands).next() else {
            return;
        };
        for (y, out) in rows.chunks_exact_mut(stride).enumerate() {
            if let Err(e) = row((i * ROWS + y) as u32, out) {
                *lock(&result) = Err(e);
                return;
            }
        }
    });
    let result = result.into_inner().unwrap_or_else(PoisonError::into_inner);
    result.map(|()| data)
}

/// An HDR gain map, ready to be applied.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct GainMap {
    /// Width of the gain map (usually half the image width), after rotation and mirroring.
    pub width: u32,
    /// Height of the gain map.
    pub height: u32,
    /// Linear gains in `0.0..=1.0`, one per gain map pixel, row-major.
    pub data: Vec<f32>,
    /// Ratio of the brightest HDR white to SDR white (at least 1), from the photo's metadata.
    pub headroom: f32,
}

impl GainMap {
    /// The gain at image position (`x`, `y`) of an image of size `width`×`height`, with
    /// bilinear interpolation.
    pub fn sample(&self, x: u32, y: u32, width: u32, height: u32) -> f32 {
        self.at(
            between(x, width, self.width),
            between(y, height, self.height),
        )
    }

    fn at(&self, x: (u32, u32, f32), y: (u32, u32, f32)) -> f32 {
        bilinear(|x, y| self.data[(y * self.width + x) as usize], x, y)
    }
}

/// A decoded HDR image.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct HdrImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Display headroom ratio represented by `data`: 1.0 for an SDR transfer without a gain map,
    /// about 49.3 for PQ and 4.9 for HLG without one.
    pub headroom: f32,
    /// Linear RGB, 3 values per pixel, row-major. 1.0 is SDR white (203 cd/m² under BT.2408);
    /// highlights go up to `headroom`. The primaries are those of the image (Display P3 for
    /// iPhone photos).
    pub data: Vec<f32>,
    /// Whether the file has a gain map that is damaged or not supported: `data` is then the image
    /// without it. [`read_gain_map`] tells what is wrong.
    pub gain_map_failed: bool,
}

/// What a gain map gave, or `None` with `failed` set if it is damaged: the image still shows
/// without it. Cancelling and going over the limits stay errors.
fn optional<T>(gain_map: Result<T, Error>, failed: &mut bool) -> Result<Option<T>, Error> {
    match gain_map {
        Ok(gain_map) => Ok(Some(gain_map)),
        Err(e @ (Error::Cancelled | Error::LimitExceeded(_))) => Err(e),
        Err(_) => {
            *failed = true;
            Ok(None)
        }
    }
}

/// Tone-mapping curve used by [`HdrImage::tone_map_with`] and HDR display conversions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ToneMapCurve {
    /// Hue-preserving soft shoulder (default, matching [`HdrImage::tone_map`]): preserves diffuse
    /// SDR tones below the knee linearly and rolls highlights off smoothly to `target_headroom`.
    #[default]
    SoftShoulder,
    /// Extended Reinhard curve scaled so image peak luminance maps cleanly into `0..=target_headroom`.
    Reinhard,
    /// ACES filmic approximation (Narkowicz fit), normalized into `0..=target_headroom`.
    Aces,
    /// Uncharted 2 (John Hable) filmic curve, normalized into `0..=target_headroom`.
    Hable,
}

fn hable_partial(x: f32) -> f32 {
    const A: f32 = 0.15;
    const B: f32 = 0.50;
    const C: f32 = 0.10;
    const D: f32 = 0.20;
    const E: f32 = 0.02;
    const F: f32 = 0.30;
    ((x * (A * x + C * B) + D * E) / (x * (A * x + B) + D * F)) - E / F
}

fn aces_raw(x: f32) -> f32 {
    (x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14)
}

impl HdrImage {
    /// An image made of `data`: linear RGB, 3 values per pixel, row-major.
    pub const fn new(width: u32, height: u32, headroom: f32, data: Vec<f32>) -> Self {
        Self {
            width,
            height,
            headroom,
            data,
            gain_map_failed: false,
        }
    }

    /// Tone-maps this HDR image to a target display's white headroom (`1.0` for SDR, or higher for
    /// an HDR display relative to 203 cd/m² reference white).
    ///
    /// Uses a hue-preserving maximum-channel roll-off shoulder above a knee (`1.0` for target
    /// headrooms of `2.0` or more, transitioning to `0.5` for SDR `1.0`) so diffuse SDR light is
    /// preserved while highlights compress smoothly into `0.0..=target_headroom`.
    pub fn tone_map(&self, target_headroom: f32) -> Self {
        self.tone_map_with(target_headroom, ToneMapCurve::SoftShoulder)
    }

    /// Tone-maps this HDR image using the selectable [`ToneMapCurve`].
    pub fn tone_map_with(&self, target_headroom: f32, curve_kind: ToneMapCurve) -> Self {
        let target = if target_headroom.is_nan() {
            1.0
        } else {
            target_headroom.max(1.0)
        };
        if target.is_infinite() {
            return Self {
                gain_map_failed: self.gain_map_failed,
                width: self.width,
                height: self.height,
                headroom: self.headroom,
                data: self.data.iter().map(|&v| v.max(0.0)).collect(),
            };
        }
        let actual_max = self
            .data
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .fold(0.0f32, f32::max);
        if actual_max <= target && matches!(curve_kind, ToneMapCurve::SoftShoulder) {
            return Self {
                gain_map_failed: self.gain_map_failed,
                width: self.width,
                height: self.height,
                headroom: self.headroom.min(target),
                data: self.data.iter().map(|&v| v.max(0.0)).collect(),
            };
        }
        let knee = if target > 1.0 {
            (0.5 * target).min(1.0)
        } else {
            0.5
        };
        let slope = (actual_max - knee) / (target - knee).max(f32::EPSILON);
        let white_ratio = (actual_max / target).max(1.0);
        let aces_white = aces_raw(white_ratio).max(f32::EPSILON);
        let hable_white = hable_partial(white_ratio * 2.0).max(f32::EPSILON);
        let curve = |x: f32| match curve_kind {
            ToneMapCurve::SoftShoulder => {
                if x <= knee {
                    x
                } else {
                    let t = ((x - knee) / (actual_max - knee)).clamp(0.0, 1.0);
                    knee + (target - knee) * slope * t / (1.0 + (slope - 1.0) * t)
                }
            }
            ToneMapCurve::Reinhard => {
                let u = x / target;
                target * u * (1.0 + u / (white_ratio * white_ratio)) / (1.0 + u)
            }
            ToneMapCurve::Aces => {
                let u = x / target;
                target * (aces_raw(u) / aces_white).clamp(0.0, 1.0)
            }
            ToneMapCurve::Hable => {
                let u = (x / target) * 2.0;
                target * (hable_partial(u) / hable_white).clamp(0.0, 1.0)
            }
        };
        let mut data = Vec::with_capacity(self.data.len());
        for px in self.data.chunks_exact(3) {
            let rgb = [px[0].max(0.0), px[1].max(0.0), px[2].max(0.0)];
            let largest = rgb[0].max(rgb[1]).max(rgb[2]);
            let scale = if largest > 0.0 {
                curve(largest) / largest
            } else {
                0.0
            };
            data.extend_from_slice(&[rgb[0] * scale, rgb[1] * scale, rgb[2] * scale]);
        }
        Self {
            gain_map_failed: self.gain_map_failed,
            width: self.width,
            height: self.height,
            headroom: self.headroom.min(target),
            data,
        }
    }

    /// Tone-maps this image to SDR headroom (`1.0`) and encodes it as an 8-bit sRGB `Image<u8>`.
    pub fn to_srgb_rgba8(&self) -> crate::Image<u8> {
        self.to_srgb_rgba8_with(ToneMapCurve::SoftShoulder)
    }

    /// Tone-maps this image to SDR headroom (`1.0`) using `curve` and encodes it as an 8-bit
    /// sRGB `Image<u8>`.
    pub fn to_srgb_rgba8_with(&self, curve: ToneMapCurve) -> crate::Image<u8> {
        self.to_encoded_samples::<u8>(8, curve, false)
    }

    /// Tone-maps this image to SDR headroom (`1.0`) and encodes it as an sRGB [`crate::Image`] at
    /// `bit_depth` (clamped to `8..=16`).
    pub fn to_srgb(&self, bit_depth: u8) -> crate::Image<u16> {
        self.to_srgb_with(bit_depth, ToneMapCurve::SoftShoulder)
    }

    /// Tone-maps this image to SDR headroom (`1.0`) using `curve` and encodes it as an sRGB
    /// [`crate::Image`] at `bit_depth` (clamped to `8..=16`).
    pub fn to_srgb_with(&self, bit_depth: u8, curve: ToneMapCurve) -> crate::Image<u16> {
        self.to_encoded_samples::<u16>(bit_depth.clamp(8, 16), curve, false)
    }

    /// Tone-maps this image to SDR headroom (`1.0`), converts linear sRGB/Rec.709 primaries to
    /// Display P3, and encodes it as an 8-bit Display P3 `Image<u8>`.
    pub fn to_display_p3_rgba8(&self) -> crate::Image<u8> {
        self.to_display_p3_rgba8_with(ToneMapCurve::SoftShoulder)
    }

    /// Tone-maps this image to SDR headroom (`1.0`) using `curve`, converts linear sRGB/Rec.709
    /// primaries to Display P3, and encodes it as an 8-bit Display P3 `Image<u8>`.
    pub fn to_display_p3_rgba8_with(&self, curve: ToneMapCurve) -> crate::Image<u8> {
        self.to_encoded_samples::<u8>(8, curve, true)
    }

    /// Tone-maps this image to SDR headroom (`1.0`), converts linear sRGB/Rec.709 primaries to
    /// Display P3, and encodes it as a Display P3 [`crate::Image`] at `bit_depth` (`8..=16`).
    pub fn to_display_p3(&self, bit_depth: u8) -> crate::Image<u16> {
        self.to_display_p3_with(bit_depth, ToneMapCurve::SoftShoulder)
    }

    /// Tone-maps this image to SDR headroom (`1.0`) using `curve`, converts linear sRGB/Rec.709
    /// primaries to Display P3, and encodes it as a Display P3 [`crate::Image`] at `bit_depth`
    /// (`8..=16`).
    pub fn to_display_p3_with(&self, bit_depth: u8, curve: ToneMapCurve) -> crate::Image<u16> {
        self.to_encoded_samples::<u16>(bit_depth.clamp(8, 16), curve, true)
    }

    fn to_encoded_samples<S: crate::Sample>(
        &self,
        bit_depth: u8,
        curve: ToneMapCurve,
        display_p3: bool,
    ) -> crate::Image<S> {
        let max = ((1u32 << bit_depth) - 1) as u16;
        let max_f = f32::from(max);
        let sdr = self.tone_map_with(1.0, curve);
        let mut data = Vec::with_capacity(sdr.data.len() / 3 * 4);
        for px in sdr.data.chunks_exact(3) {
            let rgb = if display_p3 {
                crate::icc::srgb_to_display_p3_linear([px[0], px[1], px[2]])
            } else {
                [px[0], px[1], px[2]]
            };
            data.push(S::from_u16(
                (crate::icc::linear_to_srgb(rgb[0]) * max_f)
                    .round()
                    .clamp(0.0, max_f) as u16,
            ));
            data.push(S::from_u16(
                (crate::icc::linear_to_srgb(rgb[1]) * max_f)
                    .round()
                    .clamp(0.0, max_f) as u16,
            ));
            data.push(S::from_u16(
                (crate::icc::linear_to_srgb(rgb[2]) * max_f)
                    .round()
                    .clamp(0.0, max_f) as u16,
            ));
            data.push(S::from_u16(max));
        }
        crate::Image::new(self.width, self.height, bit_depth, false, data)
    }
}

/// Reads the HDR gain map of the primary image, if the file has an ISO 21496-1 (`tmap`) or valid
/// Apple (`urn:com:apple:photo:2020:aux:hdrgainmap`) gain map. ISO 21496-1 metadata is preferred
/// when present, matching [`decode_hdr`].
pub fn read_gain_map(bytes: &[u8]) -> Result<Option<GainMap>, Error> {
    read_gain_map_with_options(bytes, &Options::default())
}

/// Like [`read_gain_map`], with options.
pub fn read_gain_map_with_options(
    bytes: &[u8],
    options: &Options,
) -> Result<Option<GainMap>, Error> {
    read_gain_map_from_file(&format::heif(bytes)?, options)
}

pub(crate) fn read_gain_map_from_file(
    file: &HeifFile<'_>,
    options: &Options,
) -> Result<Option<GainMap>, Error> {
    if let Some(map) = iso21496::read_gain_map(file, options)? {
        return Ok(Some(map));
    }
    Ok(gain_map(file, options, None)?.map(|(map, _)| map))
}

/// Decodes an ISO 21496-1 or Apple gain-mapped image, or an image with a PQ or HLG transfer, in
/// linear light. ISO 21496-1 metadata is preferred when present; the default display headroom
/// limit is [`APPLE_MAX_HEADROOM`]. Files without a usable gain map or HDR transfer give the base
/// image in linear light, with a headroom of 1.
pub fn decode_hdr(bytes: &[u8]) -> Result<HdrImage, Error> {
    decode_hdr_with_options(bytes, &Options::default(), APPLE_MAX_HEADROOM)
}

/// Like [`decode_hdr`], with options and a headroom limit, for example the headroom of the
/// target display (`f32::INFINITY` for the full headroom stored in the photo). For ISO gain maps,
/// this selects an interpolation between the base and alternate renditions.
///
/// The limit applies to gain maps. PQ and HLG transfers are returned over their full range
/// ([`HdrImage::headroom`] is then about 49.3 and 4.9), with no tone mapping: a display pipeline
/// that cannot show that range has to tone-map the result, or use
/// [`decode_srgb`](crate::decode_srgb) for an SDR image.
pub fn decode_hdr_with_options(
    bytes: &[u8],
    options: &Options,
    max_headroom: f32,
) -> Result<HdrImage, Error> {
    let file = format::heif(bytes)?;
    decode_hdr_from_file(&file, options, max_headroom, None, None)
}

/// Like [`decode_hdr_with_options`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_hdr_with_control(
    bytes: &[u8],
    options: &Options,
    max_headroom: f32,
    control: &DecodeControl,
) -> Result<HdrImage, Error> {
    control.check()?;
    let file = format::heif(bytes)?;
    decode_hdr_from_file(&file, options, max_headroom, None, Some(control))
}

/// Like [`decode_hdr`], decoding only `region` from the base image and sampling any gain map
/// over the matching area.
pub fn decode_hdr_region(bytes: &[u8], region: Region) -> Result<HdrImage, Error> {
    decode_hdr_region_with_options(bytes, region, &Options::default(), APPLE_MAX_HEADROOM)
}

/// Like [`decode_hdr_region`], with decoding options and a headroom limit.
pub fn decode_hdr_region_with_options(
    bytes: &[u8],
    region: Region,
    options: &Options,
    max_headroom: f32,
) -> Result<HdrImage, Error> {
    let file = format::heif(bytes)?;
    decode_hdr_from_file(&file, options, max_headroom, Some(region), None)
}

/// Like [`decode_hdr_region_with_options`], with a [`DecodeControl`] for cancellation and
/// progress.
pub fn decode_hdr_region_with_control(
    bytes: &[u8],
    region: Region,
    options: &Options,
    max_headroom: f32,
    control: &DecodeControl,
) -> Result<HdrImage, Error> {
    control.check()?;
    let file = format::heif(bytes)?;
    decode_hdr_from_file(&file, options, max_headroom, Some(region), Some(control))
}

pub(crate) fn tmap_item_ids(file: &HeifFile<'_>) -> Vec<ItemId> {
    iso21496::item_ids(file)
}

pub(crate) fn decode_hdr_from_file(
    file: &HeifFile<'_>,
    options: &Options,
    max_headroom: f32,
    region: Option<Region>,
    control: Option<&DecodeControl>,
) -> Result<HdrImage, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    let mut failed = false;
    let iso =
        iso21496::decode_controlled(file, options, max_headroom, region, control, &mut failed);
    if let Some(hdr) = iso? {
        return Ok(hdr);
    }
    let decode = if has_8_bits(file, file.primary_id) {
        decode_without_iso::<u8>
    } else {
        decode_without_iso::<u16>
    };
    decode(file, options, max_headroom, region, control, failed)
}

/// Whether the samples of an item are of 8 bits: they then take half the memory, and most photos
/// have no others.
fn has_8_bits(file: &HeifFile<'_>, id: ItemId) -> bool {
    item_info(file, id).is_ok_and(|info| info.bit_depth == 8)
}

/// The part of the memory budget that is left to an image while the linear pixels, 12 bytes each,
/// are held next to it.
fn beside_linear<S: Sample>(options: &Options) -> Options {
    let coded = 4 * size_of::<S>() as u64;
    options.with_memory_share(coded, coded + 12)
}

/// Decodes the primary image, with its Apple gain map or its HDR transfer if any. `failed` tells
/// that it has a damaged gain map of the other kind.
fn decode_without_iso<S: Sample>(
    file: &HeifFile<'_>,
    options: &Options,
    max_headroom: f32,
    region: Option<Region>,
    control: Option<&DecodeControl>,
    mut failed: bool,
) -> Result<HdrImage, Error> {
    let map_options = &beside_linear::<u16>(options);
    let options = &beside_linear::<S>(options);
    let transfer = Transfer::from_nclx(crate::nclx(file, file.primary_id)?.map(|(_, t)| t));
    let full_size = if region.is_some() {
        let info = item_info(file, file.primary_id)?;
        Some((info.width, info.height))
    } else {
        None
    };
    let sdr = match region {
        Some(r) => decode_region_item::<S>(file, file.primary_id, r, options, control)?,
        None => decode_item_controlled::<S>(file, file.primary_id, 0, options, control)?,
    };
    if sdr.width == 0 || sdr.height == 0 {
        return Err(Error::Invalid("image size is zero"));
    }
    let (x0, y0, full_w, full_h) = match (region, full_size) {
        (Some(r), Some((fw, fh))) => (r.x, r.y, fw, fh),
        _ => (0, 0, sdr.width, sdr.height),
    };
    if let Some(c) = control {
        c.check()?;
    }
    let gain = optional(gain_map(file, map_options, control), &mut failed)?.flatten();
    let gain = gain.map(|(mut g, apple_limit)| {
        let limit = if max_headroom == APPLE_MAX_HEADROOM {
            apple_limit
        } else {
            max_headroom
        };
        g.headroom = g.headroom.min(limit).max(1.0);
        g
    });

    let linearizer = Linearizer::new(transfer, sdr.max_value());
    let (w, h) = (sdr.width, sdr.height);
    let gain_columns: Vec<_> = gain
        .iter()
        .flat_map(|g| (0..w).map(|x| between(x0 + x, full_w, g.width)))
        .collect();
    let data = linear_rows((w, h), options.threads(), |y, out| {
        if let Some(c) = control {
            c.check()?;
        }
        let start = y as usize * w as usize * 4;
        let pixels = sdr.data[start..start + w as usize * 4].chunks_exact(4);
        let linear = pixels.map(|px| linearizer.apply([px[0], px[1], px[2]].map(S::to_u16)));
        let out = out.chunks_exact_mut(3).zip(linear);
        if let Some(g) = &gain {
            let row = between(y0 + y, full_h, g.height);
            for ((out, linear), &column) in out.zip(&gain_columns) {
                let factor = 1.0 + (g.headroom - 1.0) * g.at(column, row);
                out.copy_from_slice(&linear.map(|value| value * factor));
            }
        } else {
            out.for_each(|(out, linear)| out.copy_from_slice(&linear));
        }
        Ok(())
    })?;
    let base_headroom = transfer.headroom();
    Ok(HdrImage {
        width: w,
        height: h,
        headroom: gain
            .as_ref()
            .map_or(base_headroom, |g| base_headroom * g.headroom),
        gain_map_failed: failed && gain.is_none(),
        data,
    })
}

/// The Apple gain map of the primary image, and the headroom up to which ImageIO applies it.
fn gain_map(
    file: &HeifFile<'_>,
    options: &Options,
    control: Option<&DecodeControl>,
) -> Result<Option<(GainMap, f32)>, Error> {
    let primary = file.primary_id;
    let mut aux_items = file.referencing_items(primary, b"auxl").into_iter();
    let found = aux_items.try_fold(None, |found, aux| -> Result<_, Error> {
        if found.is_some() {
            return Ok(found);
        }
        let is_gain_map = file
            .item_properties(aux)?
            .any(|p| matches!(p, Property::AuxiliaryType(t) if t == APPLE_GAIN_MAP));
        Ok(is_gain_map.then_some(aux))
    })?;
    let Some(aux) = found else {
        return Ok(None);
    };
    // Apple: the gain map is valid only with the `HDRGainMapVersion` key, and a headroom next to it
    // (since version 2) or both MakerNote tags.
    let xmp = file.xmp(aux)?.unwrap_or_default();
    if !xmp.windows(17).any(|w| w == b"HDRGainMapVersion") {
        return Ok(None);
    }
    let (headroom, limit) = if let Some(headroom) = xmp_headroom(&xmp) {
        (headroom, APPLE_MAX_HEADROOM)
    } else {
        let exif = file.exif(primary)?;
        let tags = exif
            .as_deref()
            .and_then(Exif::parse)
            .and_then(|e| e.apple_hdr_tags());
        let Some((m33, m48)) = tags else {
            return Ok(None);
        };
        let limit = if m48 > 0.0 { 4.0 } else { APPLE_MAX_HEADROOM };
        (apple_headroom(m33, m48), limit)
    };

    let image = decode_item_controlled::<u16>(file, aux, 0, options, control)?;
    if image.width == 0 || image.height == 0 {
        return Err(Error::Invalid("gain map size is zero"));
    }
    // Grayscale: the red channel holds the gain map samples, encoded with a 2.2 gamma.
    let max = image.max_value();
    let light: Vec<f32> = (0..=max)
        .map(|v| (f32::from(v) / f32::from(max)).powf(2.2))
        .collect();
    let data = image
        .data
        .chunks_exact(4)
        .map(|p| light[usize::from(p[0].min(max))])
        .collect();
    let map = GainMap {
        width: image.width,
        height: image.height,
        data,
        headroom,
    };
    Ok(Some((map, limit)))
}

/// The `HDRGainMapHeadroom` of the XMP of an Apple gain map, an element or an attribute.
fn xmp_headroom(xmp: &[u8]) -> Option<f32> {
    let xmp = String::from_utf8_lossy(xmp);
    let (_, rest) = xmp.split_once("HDRGainMapHeadroom")?;
    let value = rest.trim_start_matches(['=', '>', '"', '\'', ' ']);
    let end = value.find(['<', '"', '\'', ' ']).unwrap_or(value.len());
    let headroom: f32 = value[..end].parse().ok()?;
    (headroom.is_finite() && headroom >= 1.0).then_some(headroom)
}

/// sRGB transfer function to linear light.
pub(crate) fn srgb_to_linear(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_headroom_of_apple_xmp() {
        let element = b"<G:HDRGainMapHeadroom>6.905872</G:HDRGainMapHeadroom>";
        assert_eq!(xmp_headroom(element), Some(6.905_872));
        assert_eq!(xmp_headroom(b"G:HDRGainMapHeadroom=\"3.5\" x"), Some(3.5));
        for bad in ["", ">", ">NaN<", ">inf<", ">0.5<", ">-3<", ">x<", ">\u{e9}"] {
            let xmp = format!("HDRGainMapHeadroom{bad}");
            assert_eq!(xmp_headroom(xmp.as_bytes()), None, "{bad}");
        }
    }

    #[test]
    fn transfer_functions() {
        assert!((srgb_to_linear(1.0) - 1.0).abs() < 1e-6);
        assert!((srgb_to_linear(0.5) - 0.214).abs() < 1e-3);
    }

    #[test]
    fn pq_and_hlg_linearization() {
        // PQ 0.58 is the BT.2408 reference white; 1.0 is the 10 000 cd/m² peak.
        assert_eq!(pq_to_linear(0.0), 0.0);
        assert!((pq_to_linear(0.58) - 1.0).abs() < 0.01);
        assert!((pq_to_linear(1.0) - 49.261).abs() < 0.01);

        // HLG 0.75 is the reference white; 1.0 is the nominal 1 000 cd/m² peak.
        let hlg = Linearizer::new(Transfer::Hlg, 1000);
        assert_eq!(hlg.apply([0; 3]), [0.0; 3]);
        assert!((hlg.apply([750; 3])[0] - 1.0).abs() < 0.01);
        assert!((hlg.apply([1000; 3])[0] - 4.926).abs() < 0.01);
    }

    #[test]
    fn linearizer_scales_by_coded_depth() {
        let pq = Linearizer::new(Transfer::Pq, 1023);
        assert_eq!(pq.apply([0, 0, 0]), [0.0; 3]);
        assert!((pq.apply([1023, 0, 0])[0] - 49.261).abs() < 0.02);
        let sdr = Linearizer::new(Transfer::Sdr, 255);
        assert!((sdr.apply([255, 0, 0])[0] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn bilinear_sampling() {
        let g = GainMap {
            width: 2,
            height: 1,
            data: vec![0.0, 1.0],
            headroom: 2.0,
        };
        // A 4-pixel-wide image over a 2-pixel gain map: edges clamp, the middle interpolates.
        let row: Vec<f32> = (0..4).map(|x| g.sample(x, 0, 4, 1)).collect();
        assert_eq!(row, vec![0.0, 0.25, 0.75, 1.0]);
    }

    #[test]
    fn rows_of_light_are_each_in_their_place() {
        for (threads, height) in [(1, 100), (4, 100), (4, 1)] {
            let fill = |y: u32, out: &mut [f32]| {
                out.fill(y as f32);
                Ok(())
            };
            let data = linear_rows((5, height), threads, fill).unwrap();
            let expected: Vec<f32> = (0..height).flat_map(|y| [y as f32; 15]).collect();
            assert_eq!(data, expected);
            let failed = linear_rows((5, height), threads, |y, _| {
                if y == height - 1 {
                    Err(Error::Cancelled)
                } else {
                    Ok(())
                }
            });
            assert!(matches!(failed, Err(Error::Cancelled)));
        }
    }
}
