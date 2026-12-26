//! Colour management to sRGB, from an ICC profile or from `nclx` colour information.
//!
//! Most phones write a *matrix/TRC* RGB ICC profile (`Display P3`, `sRGB`, `Adobe RGB`…):
//! a per-channel tone curve and a 3×3 matrix to the XYZ profile connection space. Some
//! cameras and capture tools write a *LUT* profile instead (`A2B1`/`A2B0`, of type `lut8`,
//! `lut16` or `lutAtoB`). This module reads both and converts the pixel values to sRGB,
//! which is what a viewer without colour management expects.
//!
//! LUT profiles are read for RGB, CMYK and Lab input spaces with an XYZ or Lab connection space.
//! Output (`B2A`) tables are not needed to decode. Grey profiles (monochrome photos) are read
//! through their `kTRC` tone curve. Profiles in another input space (such as XYZ) are refused with
//! [`Error::Unsupported`](crate::Error::Unsupported).
//!
//! Files that carry no ICC profile but `nclx` colour information are converted from those
//! primaries and transfer function instead.

use crate::control::ControlExt as _;
use crate::hdr::{Linearizer, Transfer};
use crate::image::{Image, Sample};
use crate::{DecodeControl, Error};

/// Pixels processed between cancellation checks inside colour conversion loops.
const CANCEL_CHECK_INTERVAL: usize = 16_384;

fn default_color_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(1, usize::from)
        .clamp(1, 16)
}

/// The sRGB white point (D65), as XYZ with Y = 1.
const D65: [f32; 3] = [0.950_456, 1.0, 1.089_058];

/// The ICC profile connection space illuminant (D50), as XYZ with Y = 1.
const D50: [f32; 3] = [0.964_2, 1.0, 0.824_9];

/// The largest PCS XYZ value an ICC profile encodes: `u1Fixed15Number` `0xFFFF`.
const MAX_ENCODEABLE_XYZ: f32 = 1.0 + 32767.0 / 32768.0;

/// XYZ (D65) to linear sRGB.
const XYZ_TO_SRGB: [[f32; 3]; 3] = [
    [3.240_454, -1.537_139, -0.498_531],
    [-0.969_266, 1.876_011, 0.041_556],
    [0.055_643, -0.204_026, 1.057_225],
];

/// XYZ (D65) to linear Display P3.
const XYZ_TO_DISPLAY_P3: [[f32; 3]; 3] = [
    [2.493_497, -0.931_384, -0.402_711],
    [-0.829_489, 1.762_664, 0.023_625],
    [0.035_846, -0.076_172, 0.956_884],
];

/// XYZ (D65) to linear Rec. 2020.
const XYZ_TO_REC2020: [[f32; 3]; 3] = [
    [1.716_651_2, -0.355_670_8, -0.253_366_3],
    [-0.666_684_4, 1.616_481_2, 0.015_768_5],
    [0.017_639_9, -0.042_770_6, 0.942_103_1],
];

/// XYZ (D65) to linear Adobe RGB (1998).
const XYZ_TO_ADOBE_RGB: [[f32; 3]; 3] = [
    [2.041_369, -0.564_946_4, -0.344_694_4],
    [-0.969_266, 1.876_010_8, 0.041_556],
    [0.013_447_4, -0.118_389_7, 1.015_409_6],
];

/// Linear sRGB (D65) to linear Display P3 (D65).
pub(crate) const SRGB_TO_DISPLAY_P3: [[f32; 3]; 3] = [
    [0.822_462, 0.177_538, 0.0],
    [0.033_194, 0.966_806, 0.0],
    [0.017_083, 0.072_397, 0.910_520],
];

/// Target RGB output colour space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetColorSpace {
    Srgb,
    DisplayP3,
    Rec2020,
    AdobeRgb,
}

impl TargetColorSpace {
    const fn xyz_to_rgb(self) -> [[f32; 3]; 3] {
        match self {
            Self::Srgb => XYZ_TO_SRGB,
            Self::DisplayP3 => XYZ_TO_DISPLAY_P3,
            Self::Rec2020 => XYZ_TO_REC2020,
            Self::AdobeRgb => XYZ_TO_ADOBE_RGB,
        }
    }

    fn encode(self, linear: f32) -> f32 {
        match self {
            Self::Srgb | Self::DisplayP3 => linear_to_srgb(linear),
            Self::Rec2020 => linear_to_rec2020(linear),
            Self::AdobeRgb => linear_to_adobe_rgb(linear),
        }
    }
}

/// ICC rendering intent used when converting to a custom output ICC profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderingIntent {
    /// Perceptual (`B2A0`).
    Perceptual,
    /// Relative colorimetric (`B2A1`).
    #[default]
    RelativeColorimetric,
    /// Saturation (`B2A2`).
    Saturation,
    /// Absolute colorimetric (`B2A1` without D50 white-point scaling).
    AbsoluteColorimetric,
}

pub(crate) fn srgb_to_display_p3_linear(rgb: [f32; 3]) -> [f32; 3] {
    mul(SRGB_TO_DISPLAY_P3, rgb)
}

/// Bradford chromatic adaptation, and its inverse.
const BRADFORD: [[f32; 3]; 3] = [
    [0.8951, 0.2664, -0.1614],
    [-0.7502, 1.7135, 0.0367],
    [0.0389, -0.0685, 1.0296],
];
const BRADFORD_INV: [[f32; 3]; 3] = [
    [0.986_993, -0.147_054, 0.159_963],
    [0.432_305, 0.518_360, 0.049_291],
    [-0.008_529, 0.040_043, 0.968_487],
];

/// The identity 3×3 matrix.
const IDENTITY: [[f32; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// A per-channel tone curve, encoded value to linear light.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Curve {
    /// Linear: the encoded value is already linear.
    Identity,
    /// A pure power law.
    Gamma(f32),
    /// The sRGB transfer function.
    Srgb,
    /// The Rec. 709 / Rec. 601 / Rec. 2020 transfer function.
    Rec709,
    /// The SMPTE ST 240 (H.273 transfer characteristics 7) transfer function.
    Smpte240M,
    /// The SMPTE ST 428-1 (H.273 transfer characteristics 17) transfer function.
    Smpte428,
    /// An ICC `curv` curve: linear values at evenly spaced encoded values.
    Sampled(Vec<f32>),
    /// An ICC `para` curve: function type and up to seven parameters.
    Parametric { function: u16, params: [f32; 7] },
}

impl Curve {
    /// Linear light for the encoded value `x`, in `0.0..=1.0`.
    fn apply(&self, x: f32) -> f32 {
        let x = x.clamp(0.0, 1.0);
        match self {
            Self::Identity => x,
            Self::Gamma(g) => x.powf(*g),
            Self::Srgb => {
                if x <= 0.040_45 {
                    x / 12.92
                } else {
                    ((x + 0.055) / 1.055).powf(2.4)
                }
            }
            Self::Rec709 => {
                if x < 0.081 {
                    x / 4.5
                } else {
                    ((x + 0.099) / 1.099).powf(1.0 / 0.45)
                }
            }
            Self::Smpte240M => {
                // H.273 Table 3, code 7: V = 4 L below L = 0.0228, so the encoded break is 0.0912.
                if x < 0.091_2 {
                    x / 4.0
                } else {
                    ((x + 0.111_5) / 1.111_5).powf(1.0 / 0.45)
                }
            }
            Self::Smpte428 => {
                // H.273 Table 3, code 17: L = (52.37 / 48) * V^2.6 (48 cd/m² reference white,
                // 52.37 cd/m² peak so D65 Z = 1.089 fits in V <= 1).
                (52.37 / 48.0) * x.powf(2.6)
            }
            Self::Sampled(values) => {
                let position = x * (values.len() - 1) as f32;
                let low = position as usize;
                let high = (low + 1).min(values.len() - 1);
                let fraction = position - low as f32;
                values[low] * (1.0 - fraction) + values[high] * fraction
            }
            Self::Parametric { function, params } => {
                let [g, a, b, c, d, e, f] = *params;
                match function {
                    0 => x.powf(g),
                    1 => {
                        if x >= -b / a {
                            (a * x + b).powf(g)
                        } else {
                            0.0
                        }
                    }
                    2 => {
                        if x >= -b / a {
                            (a * x + b).powf(g) + c
                        } else {
                            c
                        }
                    }
                    3 => {
                        if x >= d {
                            (a * x + b).powf(g)
                        } else {
                            c * x
                        }
                    }
                    _ => {
                        if x >= d {
                            (a * x + b).powf(g) + e
                        } else {
                            c * x + f
                        }
                    }
                }
            }
        }
    }

    /// Inverse of `apply`: encoded value in `0.0..=1.0` for linear `y`.
    fn invert(&self, y: f32) -> f32 {
        if matches!(self, Self::Smpte428) {
            // Linear CIE XYZ values reach 52.37 / 48.0 (~1.091), so do not clamp `y` to 1.0 first.
            return (y.max(0.0) * (48.0 / 52.37))
                .clamp(0.0, 1.0)
                .powf(1.0 / 2.6);
        }
        let y = y.clamp(0.0, 1.0);
        match self {
            Self::Identity => y,
            Self::Gamma(g) => {
                if *g > 0.0 {
                    y.powf(1.0 / *g)
                } else {
                    y
                }
            }
            Self::Srgb => linear_to_srgb(y),
            Self::Rec709 => linear_to_rec2020(y),
            Self::Smpte240M => {
                // H.273 Table 3, code 7: alpha = 1.1115, beta = 0.0228, slope 4, exponent 0.45.
                if y < 0.022_8 {
                    4.0 * y
                } else {
                    1.111_5 * y.powf(0.45) - 0.111_5
                }
            }
            Self::Smpte428 => unreachable!(),
            Self::Sampled(_) | Self::Parametric { .. } => {
                let (mut lo, mut hi) = (0.0f32, 1.0f32);
                for _ in 0..16 {
                    let mid = 0.5 * (lo + hi);
                    if self.apply(mid) < y {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                0.5 * (lo + hi)
            }
        }
    }
}

/// The `nclx` transfer characteristics of a code point, as a curve to linear light.
///
/// Phones write the video curves (Rec. 709, 601, 2020) for photos that are sRGB or Display P3: with
/// these primaries they are read as sRGB, as Apple does, or the photo would come out too light.
fn transfer_curve(primaries: u16, transfer: u16) -> Option<Curve> {
    match transfer {
        0 | 2 | 13 => Some(Curve::Srgb), // unspecified, sRGB, IEC 61966-2-1
        1 | 6 | 14 | 15 if matches!(primaries, 0 | 1 | 2 | 12) => Some(Curve::Srgb),
        1 | 6 | 14 | 15 => Some(Curve::Rec709), // Rec. 709, 601, 2020 10/12-bit
        7 => Some(Curve::Smpte240M),            // SMPTE ST 240
        17 => Some(Curve::Smpte428),            // SMPTE ST 428-1
        4 => Some(Curve::Gamma(2.2)),
        5 => Some(Curve::Gamma(2.8)),
        8 => Some(Curve::Identity),
        _ => None, // PQ, HLG and the rest are HDR; see `crate::hdr`.
    }
}

/// The product `a × b` of two 3×3 matrices.
fn compose(a: [[f32; 3]; 3], b: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    std::array::from_fn(|i| {
        std::array::from_fn(|j| {
            let sum: f32 = (0..3).map(|k| a[i][k] * b[k][j]).sum();
            sum
        })
    })
}

/// Applies the matrix `m` to the vector `v`.
fn mul(m: [[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    std::array::from_fn(|i| m[i][0] * v[0] + m[i][1] * v[1] + m[i][2] * v[2])
}

/// Inverts a 3×3 matrix.
fn inv3(m: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let c0 = solve3(m, [1.0, 0.0, 0.0]);
    let c1 = solve3(m, [0.0, 1.0, 0.0]);
    let c2 = solve3(m, [0.0, 0.0, 1.0]);
    [
        [c0[0], c1[0], c2[0]],
        [c0[1], c1[1], c2[1]],
        [c0[2], c1[2], c2[2]],
    ]
}

/// Bradford-adapts colour from the white point `source` to `target`.
fn adapt(source: [f32; 3], target: [f32; 3]) -> [[f32; 3]; 3] {
    let (from, to) = (mul(BRADFORD, source), mul(BRADFORD, target));
    let diagonal: [[f32; 3]; 3] = std::array::from_fn(|i| {
        std::array::from_fn(|j| if i == j { to[i] / from[i] } else { 0.0 })
    });
    compose(BRADFORD_INV, compose(diagonal, BRADFORD))
}

/// Solves `m x = b` for a 3×3 matrix (used to scale colourants to the white point).
fn solve3(m: [[f32; 3]; 3], b: [f32; 3]) -> [f32; 3] {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    // The cofactors, then the transposed cofactor matrix times `b`.
    let minor = |a: usize, c: usize, d: usize, e: usize| m[a][c] * m[d][e] - m[a][e] * m[d][c];
    let cofactor = |i: usize, j: usize| {
        let sign = if (i + j) % 2 == 0 { 1.0 } else { -1.0 };
        let value = match (i, j) {
            (0, 0) => minor(1, 1, 2, 2),
            (0, 1) => minor(1, 0, 2, 2),
            (0, 2) => minor(1, 0, 2, 1),
            (1, 0) => minor(0, 1, 2, 2),
            (1, 1) => minor(0, 0, 2, 2),
            (1, 2) => minor(0, 0, 2, 1),
            (2, 0) => minor(0, 1, 1, 2),
            (2, 1) => minor(0, 0, 1, 2),
            _ => minor(0, 0, 1, 1),
        };
        sign * value / det
    };
    [
        cofactor(0, 0) * b[0] + cofactor(1, 0) * b[1] + cofactor(2, 0) * b[2],
        cofactor(0, 1) * b[0] + cofactor(1, 1) * b[1] + cofactor(2, 1) * b[2],
        cofactor(0, 2) * b[0] + cofactor(1, 2) * b[1] + cofactor(2, 2) * b[2],
    ]
}

/// Builds an RGB→XYZ matrix from xy chromaticities (Y = 1).
fn rgb_to_xyz(
    (rx, ry): (f32, f32),
    (gx, gy): (f32, f32),
    (bx, by): (f32, f32),
    (wx, wy): (f32, f32),
) -> [[f32; 3]; 3] {
    let column = |x: f32, y: f32| [x / y, 1.0, (1.0 - x - y) / y];
    let (white, r, g, b) = (
        column(wx, wy),
        column(rx, ry),
        column(gx, gy),
        column(bx, by),
    );
    let matrix = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
    // Scale the colourant columns so that R = G = B = 1 maps to the white point.
    let scale = solve3(matrix, white);
    [
        [r[0] * scale[0], g[0] * scale[1], b[0] * scale[2]],
        [r[1] * scale[0], g[1] * scale[1], b[1] * scale[2]],
        [r[2] * scale[0], g[2] * scale[1], b[2] * scale[2]],
    ]
}

/// A linear-RGB (source primaries) to target linear RGB matrix for an `nclx` code point, or
/// `None` for primaries heifer does not know.
fn primaries_matrix(primaries: u16, target: TargetColorSpace) -> Option<[[f32; 3]; 3]> {
    // Code points are H.273 colour primaries.
    let (r, g, b, w) = match primaries {
        // 0 is reserved: some streams write it for "unspecified".
        0..=2 => {
            if target == TargetColorSpace::Srgb {
                return Some(IDENTITY);
            }
            if target == TargetColorSpace::DisplayP3 {
                return Some(SRGB_TO_DISPLAY_P3);
            }
            (
                (0.640, 0.330),
                (0.300, 0.600),
                (0.150, 0.060),
                (0.3127, 0.3290),
            )
        }
        // H.273 Table 2: 4 is BT.470 System M, with an illuminant C white point.
        4 => (
            (0.670, 0.330),
            (0.210, 0.710),
            (0.140, 0.080),
            (0.310, 0.316),
        ),
        5 => (
            (0.640, 0.330),
            (0.290, 0.600),
            (0.150, 0.060),
            (0.3127, 0.3290),
        ),
        // H.273 Table 2: primaries 7 (SMPTE ST 240) share the chromaticities of 6 (SMPTE 170M).
        6 | 7 => (
            (0.630, 0.340),
            (0.310, 0.595),
            (0.155, 0.070),
            (0.3127, 0.3290),
        ),
        // H.273 Table 2: 8 is generic film, with an illuminant C white point.
        8 => (
            (0.681, 0.319),
            (0.243, 0.692),
            (0.145, 0.049),
            (0.310, 0.316),
        ),
        9 => {
            if target == TargetColorSpace::Rec2020 {
                return Some(IDENTITY);
            }
            (
                (0.708, 0.292),
                (0.170, 0.797),
                (0.131, 0.046),
                (0.3127, 0.3290),
            )
        }
        // H.273 Table 2: 10 is SMPTE ST 428-1 (CIE 1931 XYZ). Blue has y = 0, so it cannot go
        // through `rgb_to_xyz`. Linear samples are physical CIE XYZ tristimulus values (where D65
        // white is [0.950456, 1.0, 1.089058] and ST 428-1's 52.37/48 headroom holds Z = 1.089),
        // so map straight with `xyz_to_rgb` without an E→D65 adaptation (matching ffmpeg xyz12le).
        10 => return Some(target.xyz_to_rgb()),
        11 => (
            (0.680, 0.320),
            (0.265, 0.690),
            (0.150, 0.060),
            (0.3140, 0.3510),
        ),
        12 => {
            if target == TargetColorSpace::DisplayP3 {
                return Some(IDENTITY);
            }
            (
                (0.680, 0.320),
                (0.265, 0.690),
                (0.150, 0.060),
                (0.3127, 0.3290),
            )
        }
        // H.273 Table 2: 22 is EBU Tech 3213-E.
        22 => (
            (0.630, 0.340),
            (0.295, 0.605),
            (0.155, 0.077),
            (0.3127, 0.3290),
        ),
        _ => return None,
    };
    let to_xyz = rgb_to_xyz(r, g, b, w);
    let white = mul(to_xyz, [1.0, 1.0, 1.0]);
    Some(compose(
        target.xyz_to_rgb(),
        compose(adapt(white, D65), to_xyz),
    ))
}

/// The sRGB transfer function, linear light to encoded value.
pub(crate) fn linear_to_srgb(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x <= 0.003_130_8 {
        x * 12.92
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

/// The Rec. 2020 transfer function, linear light to encoded value.
pub(crate) fn linear_to_rec2020(x: f32) -> f32 {
    const ALPHA: f32 = 1.099_296_8;
    const BETA: f32 = 0.018_053_968;
    let x = x.clamp(0.0, 1.0);
    if x < BETA {
        4.5 * x
    } else {
        ALPHA * x.powf(0.45) - (ALPHA - 1.0)
    }
}

/// The Adobe RGB (1998) transfer function, linear light to encoded value.
pub(crate) fn linear_to_adobe_rgb(x: f32) -> f32 {
    x.clamp(0.0, 1.0).powf(1.0 / 2.199_218_8)
}

/// Encodes linear target RGB to `max`-bit samples through a fine table with linear interpolation.
struct TargetEncoder {
    max: u16,
    table: Vec<f32>,
}

impl TargetEncoder {
    const STEPS: usize = 4096;

    fn new(max: u16, target: TargetColorSpace) -> Self {
        let table = (0..=Self::STEPS)
            .map(|i| target.encode(i as f32 / Self::STEPS as f32) * f32::from(max))
            .collect();
        Self { max, table }
    }

    fn encode(&self, value: f32) -> u16 {
        let position = value.clamp(0.0, 1.0) * Self::STEPS as f32;
        let low = (position as usize).min(Self::STEPS - 1);
        let fraction = position - low as f32;
        let value = self.table[low] * (1.0 - fraction) + self.table[low + 1] * fraction;
        value.round().clamp(0.0, f32::from(self.max)) as u16
    }
}

/// Converts an image to `target`: linearise with `curve`, mix with `matrix`, encode with `target`.
fn convert<S: Sample>(
    image: &mut Image<S>,
    matrix: [[f32; 3]; 3],
    target: TargetColorSpace,
    max_threads: usize,
    control: Option<&DecodeControl>,
    curve: impl Fn(usize, f32) -> f32,
) -> Result<(), Error> {
    if let Some(c) = control {
        c.check()?;
    }
    let max = u32::from(image.max_value());
    let in_scale = 1.0 / max as f32;
    // Linearising the code values through a table is much cheaper than a power per sample,
    // and exact: there are only `max + 1` of them.
    let luts: [Vec<f32>; 3] =
        std::array::from_fn(|c| (0..=max).map(|v| curve(c, v as f32 * in_scale)).collect());

    let max_abs = matrix
        .iter()
        .flat_map(|row| row.iter())
        .fold(0.0f32, |a, &b| a.max(b.abs()));
    let unit_range = luts.iter().all(|t| {
        t.iter()
            .all(|&v| v.is_finite() && (-0.01..=1.01).contains(&v))
    });

    let threads = if image.data.len() >= 256 * 1024 {
        max_threads.clamp(1, 16)
    } else {
        1
    };

    if max == 255 && max_abs <= 2.5 && unit_range {
        // 8-bit fast path: Q14 fixed-point 3×3 matrix + 16K pre-rounded L1 target LUT.
        const Q: i32 = 16384;
        const STEPS: usize = 16384;
        let luts_q: [Vec<i32>; 3] = std::array::from_fn(|c| {
            luts[c]
                .iter()
                .map(|&v| (v * Q as f32).round() as i32)
                .collect()
        });
        let m: [[i32; 3]; 3] = matrix.map(|row| row.map(|v| (v * Q as f32).round() as i32));
        let u8_lut: Vec<u8> = (0..=STEPS)
            .map(|i| {
                (target.encode(i as f32 / STEPS as f32) * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u8
            })
            .collect();
        let run_chunk = |chunk: &mut [S]| {
            for (i, pixel) in chunk.chunks_exact_mut(4).enumerate() {
                if i & (CANCEL_CHECK_INTERVAL - 1) == 0
                    && control.is_some_and(DecodeControl::is_cancelled)
                {
                    return;
                }
                let r = luts_q[0][usize::from(pixel[0].to_u16())];
                let g = luts_q[1][usize::from(pixel[1].to_u16())];
                let b = luts_q[2][usize::from(pixel[2].to_u16())];
                let tr = ((m[0][0] * r + m[0][1] * g + m[0][2] * b + (Q >> 1)) >> 14)
                    .clamp(0, STEPS as i32) as usize;
                let tg = ((m[1][0] * r + m[1][1] * g + m[1][2] * b + (Q >> 1)) >> 14)
                    .clamp(0, STEPS as i32) as usize;
                let tb = ((m[2][0] * r + m[2][1] * g + m[2][2] * b + (Q >> 1)) >> 14)
                    .clamp(0, STEPS as i32) as usize;
                pixel[0] = S::from_u16(u16::from(u8_lut[tr]));
                pixel[1] = S::from_u16(u16::from(u8_lut[tg]));
                pixel[2] = S::from_u16(u16::from(u8_lut[tb]));
            }
        };
        if threads <= 1 {
            run_chunk(&mut image.data);
        } else {
            let pixels = image.data.len() / 4;
            let chunk_pixels = pixels.div_ceil(threads);
            std::thread::scope(|scope| {
                for chunk in image.data.chunks_mut(chunk_pixels * 4) {
                    scope.spawn(move || run_chunk(chunk));
                }
            });
        }
        if let Some(c) = control {
            c.check()?;
        }
        return Ok(());
    }

    let encode = TargetEncoder::new(image.max_value(), target);
    let run_chunk = |chunk: &mut [S]| {
        for (i, pixel) in chunk.chunks_exact_mut(4).enumerate() {
            if i & (CANCEL_CHECK_INTERVAL - 1) == 0
                && control.is_some_and(DecodeControl::is_cancelled)
            {
                return;
            }
            let linear = [
                luts[0][usize::from(pixel[0].to_u16())],
                luts[1][usize::from(pixel[1].to_u16())],
                luts[2][usize::from(pixel[2].to_u16())],
            ];
            let mixed = mul(matrix, linear);
            pixel[0] = S::from_u16(encode.encode(mixed[0]));
            pixel[1] = S::from_u16(encode.encode(mixed[1]));
            pixel[2] = S::from_u16(encode.encode(mixed[2]));
        }
    };
    if threads <= 1 {
        run_chunk(&mut image.data);
    } else {
        let pixels = image.data.len() / 4;
        let chunk_pixels = pixels.div_ceil(threads);
        std::thread::scope(|scope| {
            for chunk in image.data.chunks_mut(chunk_pixels * 4) {
                scope.spawn(move || run_chunk(chunk));
            }
        });
    }
    if let Some(c) = control {
        c.check()?;
    }
    Ok(())
}

/// Converts an image to sRGB using `nclx` colour information, optionally using container
/// `peak_nits` (`clli` / `mdcv`) to guide PQ/HLG highlight tone-mapping.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn from_primaries<S: Sample>(
    image: &mut Image<S>,
    primaries: u16,
    transfer: u16,
    peak_nits: Option<f32>,
) -> Result<(), Error> {
    from_primaries_to(
        image,
        primaries,
        transfer,
        peak_nits,
        TargetColorSpace::Srgb,
    )
}

pub(crate) fn from_primaries_to<S: Sample>(
    image: &mut Image<S>,
    primaries: u16,
    transfer: u16,
    peak_nits: Option<f32>,
    target: TargetColorSpace,
) -> Result<(), Error> {
    from_primaries_to_controlled(
        image,
        primaries,
        transfer,
        peak_nits,
        target,
        default_color_threads(),
        None,
    )
}

pub(crate) fn from_primaries_to_controlled<S: Sample>(
    image: &mut Image<S>,
    primaries: u16,
    transfer: u16,
    peak_nits: Option<f32>,
    target: TargetColorSpace,
    max_threads: usize,
    control: Option<&DecodeControl>,
) -> Result<(), Error> {
    if let Some(c) = control {
        c.check()?;
    }
    let matrix = primaries_matrix(primaries, target)
        .ok_or_else(|| Error::Unsupported(format!("colour primaries {primaries}")))?;
    if matches!(transfer, 16 | 18) {
        return tone_map(
            image,
            matrix,
            transfer,
            peak_nits,
            target,
            max_threads,
            control,
        );
    }
    let curve = transfer_curve(primaries, transfer)
        .ok_or_else(|| Error::Unsupported(format!("transfer characteristics {transfer}")))?;
    if matrix == IDENTITY
        && ((curve == Curve::Srgb
            && matches!(target, TargetColorSpace::Srgb | TargetColorSpace::DisplayP3))
            || (transfer == 14 && target == TargetColorSpace::Rec2020))
    {
        // Already in the target RGB space: do not pay for a conversion, leave samples untouched.
        return Ok(());
    }
    convert(image, matrix, target, max_threads, control, |_, x| {
        curve.apply(x)
    })
}

/// Converts a PQ (16) or HLG (18) image to sRGB for an SDR display: linearise on the scale where
/// 1.0 is the BT.2408 reference white, compress the highlights into SDR, mix, encode with sRGB.
///
/// The curve leaves values up to half the reference white unchanged and rolls the rest off
/// smoothly, so that `peak` (`MaxCLL` from `clli`, `mdcv` max mastering luminance, or the
/// image's brightest code) lands on SDR white; the scale applies to the largest channel of each
/// pixel, which keeps hues. An image no brighter than SDR white is only converted.
fn tone_map<S: Sample>(
    image: &mut Image<S>,
    matrix: [[f32; 3]; 3],
    transfer: u16,
    peak_nits: Option<f32>,
    target: TargetColorSpace,
    max_threads: usize,
    control: Option<&DecodeControl>,
) -> Result<(), Error> {
    if let Some(c) = control {
        c.check()?;
    }
    const KNEE: f32 = 0.5;
    let max = image.max_value();
    let linearizer = Linearizer::new(Transfer::from_nclx(Some(transfer)), max);
    let peak = match peak_nits {
        Some(nits) if nits > 0.0 => nits / 203.0,
        _ => {
            let mut brightest = 0u16;
            for (i, p) in image.data.chunks_exact(4).enumerate() {
                if i & (CANCEL_CHECK_INTERVAL - 1) == 0
                    && let Some(c) = control
                {
                    c.check()?;
                }
                brightest = brightest.max(p[0].to_u16().max(p[1].to_u16()).max(p[2].to_u16()));
            }
            linearizer.apply([brightest; 3])[0]
        }
    };
    // Shoulder above the knee: `h(t) = a·t / (1 + (a − 1)·t)` has slope 1 at the knee and maps
    // the peak to 1.
    let slope = (peak - KNEE) / (1.0 - KNEE);
    let curve = |x: f32| {
        if peak <= 1.0 || x <= KNEE {
            x
        } else {
            let t = ((x - KNEE) / (peak - KNEE)).clamp(0.0, 1.0);
            KNEE + (1.0 - KNEE) * slope * t / (1.0 + (slope - 1.0) * t)
        }
    };
    let encode = TargetEncoder::new(max, target);
    let threads = if image.data.len() >= 256 * 1024 {
        max_threads.clamp(1, 16)
    } else {
        1
    };
    let run_chunk = |chunk: &mut [S]| {
        for (i, pixel) in chunk.chunks_exact_mut(4).enumerate() {
            if i & (CANCEL_CHECK_INTERVAL - 1) == 0
                && control.is_some_and(DecodeControl::is_cancelled)
            {
                return;
            }
            let linear =
                linearizer.apply([pixel[0].to_u16(), pixel[1].to_u16(), pixel[2].to_u16()]);
            let largest = linear[0].max(linear[1]).max(linear[2]);
            let scale = if largest > 0.0 {
                curve(largest) / largest
            } else {
                0.0
            };
            let mixed = mul(matrix, linear.map(|v| v * scale));
            pixel[0] = S::from_u16(encode.encode(mixed[0]));
            pixel[1] = S::from_u16(encode.encode(mixed[1]));
            pixel[2] = S::from_u16(encode.encode(mixed[2]));
        }
    };
    if threads <= 1 {
        run_chunk(&mut image.data);
    } else {
        let pixels = image.data.len() / 4;
        let chunk_pixels = pixels.div_ceil(threads);
        std::thread::scope(|scope| {
            for chunk in image.data.chunks_mut(chunk_pixels * 4) {
                scope.spawn(move || run_chunk(chunk));
            }
        });
    }
    if let Some(c) = control {
        c.check()?;
    }
    Ok(())
}

/// A parsed RGB, grey, CMYK or Lab ICC profile: matrix/TRC, or a LUT-based transform to the PCS.
pub(crate) enum Profile {
    MatrixTrc(MatrixTrc),
    Lut(LutProfile),
}

/// A matrix/TRC RGB profile, converted to sRGB or Display P3 through the profile connection
/// space.
pub(crate) struct MatrixTrc {
    curves: [Curve; 3],
    /// Linear RGB in the profile's primaries to D65 XYZ, or `None` for grey profiles (`IDENTITY`).
    to_xyz_d65: Option<[[f32; 3]; 3]>,
}

impl Profile {
    /// Parses an RGB, grey, CMYK or Lab ICC profile: the relative-colorimetric LUT (`A2B1`) when it
    /// has one, else the perceptual one (`A2B0`), else matrix/TRC tags for RGB; or a grey profile
    /// by its `kTRC` curve; or a direct Lab profile when no `A2B` tag is present. Profiles in
    /// another input space, or without any usable transform, are reported as unsupported.
    pub(crate) fn parse(data: &[u8]) -> Result<Self, Error> {
        if data.len() < 132 || data.get(36..40) != Some(b"acsp") {
            return Err(Error::Unsupported("malformed ICC profile".into()));
        }
        let count = u32::from_be_bytes(data[128..132].try_into().unwrap()) as usize;
        if count > (data.len() - 132) / 12 {
            return Err(Error::Unsupported("malformed ICC profile".into()));
        }
        let color_space = data.get(16..20);
        if color_space == Some(b"GRAY") {
            // A grey stays neutral: in relative colorimetry its luminance is the sRGB linear value.
            let curve = tag(data, count, b"kTRC")
                .and_then(parse_curve)
                .ok_or_else(|| {
                    Error::Unsupported("grey ICC profile without a tone curve".into())
                })?;
            return Ok(Self::MatrixTrc(MatrixTrc {
                curves: [curve.clone(), curve.clone(), curve],
                to_xyz_d65: None,
            }));
        }
        let expected_inputs = match color_space {
            Some(b"RGB ") | Some(b"Lab ") => 3,
            Some(b"CMYK") => 4,
            _ => {
                return Err(Error::Unsupported(
                    "ICC profile that is not an RGB, grey, CMYK or Lab profile".into(),
                ));
            }
        };
        let pcs = match data.get(20..24) {
            Some(b"XYZ ") => Some(Pcs::Xyz),
            Some(b"Lab ") => Some(Pcs::Lab),
            _ => None,
        };
        // Device to PCS: relative colorimetric first (what a viewer uses for photographs),
        // then perceptual. Matrix/TRC is the fallback when there is no usable LUT for RGB.
        let mut lut_error = None;
        for signature in [b"A2B1", b"A2B0"] {
            let Some(tag) = tag(data, count, signature) else {
                continue;
            };
            match pcs {
                Some(pcs) => match parse_lut(tag, pcs, expected_inputs) {
                    Ok(lut) => return Ok(Self::Lut(lut)),
                    Err(error) => lut_error = Some(error),
                },
                None => {
                    lut_error = Some(Error::Unsupported(
                        "ICC profile with an unknown connection space".into(),
                    ))
                }
            }
        }
        if color_space == Some(b"CMYK") {
            return Err(lut_error.unwrap_or_else(|| {
                Error::Unsupported("CMYK ICC profile without an A2B LUT".into())
            }));
        }
        if color_space == Some(b"Lab ") {
            if lut_error.is_none() && pcs == Some(Pcs::Lab) {
                return Ok(Self::Lut(LutProfile {
                    input_channels: 3,
                    stages: Vec::new(),
                    pcs: Pcs::Lab,
                    lab_v2: data[8] < 4,
                }));
            }
            return Err(lut_error.unwrap_or_else(|| {
                Error::Unsupported("Lab ICC profile without an A2B LUT".into())
            }));
        }
        let matrix = MatrixTrc::parse(data, count).map_err(|error| lut_error.unwrap_or(error))?;
        Ok(Self::MatrixTrc(matrix))
    }

    /// Converts the image's samples to sRGB in place.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn to_srgb<S: Sample>(&self, image: &mut Image<S>) {
        self.to_target(image, TargetColorSpace::Srgb);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn to_target<S: Sample>(&self, image: &mut Image<S>, target: TargetColorSpace) {
        let _ = self.to_target_controlled(image, target, default_color_threads(), None);
    }

    pub(crate) fn to_target_controlled<S: Sample>(
        &self,
        image: &mut Image<S>,
        target: TargetColorSpace,
        max_threads: usize,
        control: Option<&DecodeControl>,
    ) -> Result<(), Error> {
        match self {
            Self::MatrixTrc(profile) => {
                profile.to_target_controlled(image, target, max_threads, control)
            }
            Self::Lut(profile) => profile.to_target_controlled(image, target, control),
        }
    }

    pub(crate) fn to_output_profile_controlled<S: Sample>(
        &self,
        image: &mut Image<S>,
        output: &OutputProfile,
        black_point_compensation: bool,
        control: Option<&DecodeControl>,
    ) -> Result<(), Error> {
        match self {
            Self::MatrixTrc(profile) => profile.to_output_profile_controlled(
                image,
                output,
                black_point_compensation,
                control,
            ),
            Self::Lut(profile) => profile.to_output_profile_controlled(
                image,
                output,
                black_point_compensation,
                control,
            ),
        }
    }
}

/// A parsed output ICC profile (`B2A` LUT or inverted Matrix/TRC RGB).
pub(crate) enum OutputProfile {
    MatrixTrc {
        xyz_d50_to_rgb: [[f32; 3]; 3],
        curves: [Curve; 3],
        black_point_y: f32,
        intent: RenderingIntent,
        wtpt_d50: Option<[f32; 3]>,
    },
    Lut {
        lut: LutProfile,
        black_point_y: f32,
    },
}

impl OutputProfile {
    pub(crate) fn parse(data: &[u8], intent: RenderingIntent) -> Result<Self, Error> {
        if data.len() < 132 {
            return Err(Error::Unsupported("truncated ICC output profile".into()));
        }
        let color_space = &data[16..20];
        if !matches!(color_space, b"RGB " | b"CMYK" | b"Lab ") {
            return Err(Error::Unsupported(
                "ICC output profile colour space is not RGB, CMYK or Lab".into(),
            ));
        }
        let pcs = match &data[20..24] {
            b"XYZ " => Pcs::Xyz,
            b"Lab " => Pcs::Lab,
            _ => {
                return Err(Error::Unsupported(
                    "ICC output profile with an unsupported connection space".into(),
                ));
            }
        };
        let count = u32_at(data, 128).unwrap_or(0) as usize;
        if 132 + count.saturating_mul(12) > data.len() {
            return Err(Error::Unsupported("truncated ICC output tag table".into()));
        }
        let black_point_y = tag(data, count, b"bkpt")
            .filter(|t| t.get(..4) == Some(b"XYZ ") && t.len() >= 20)
            .map_or(0.0, |t| fixed(t, 12).clamp(0.0, 0.5));
        let wtpt_d50 = tag(data, count, b"wtpt")
            .filter(|t| t.get(..4) == Some(b"XYZ ") && t.len() >= 20)
            .map(|t| [fixed(t, 8), fixed(t, 12), fixed(t, 16)]);

        let order: [&[u8; 4]; 3] = match intent {
            RenderingIntent::Perceptual => [b"B2A0", b"B2A1", b"B2A2"],
            RenderingIntent::RelativeColorimetric | RenderingIntent::AbsoluteColorimetric => {
                [b"B2A1", b"B2A0", b"B2A2"]
            }
            RenderingIntent::Saturation => [b"B2A2", b"B2A1", b"B2A0"],
        };
        for sig in order {
            if let Some(t) = tag(data, count, sig)
                && let Ok(lut) = parse_output_lut(t, pcs)
            {
                return Ok(Self::Lut { lut, black_point_y });
            }
        }
        if color_space == b"RGB " && pcs == Pcs::Xyz {
            let m = MatrixTrc::parse(data, count)?;
            let xyz = |signature: &[u8; 4]| -> Option<[f32; 3]> {
                let t = tag(data, count, signature)?;
                if t.get(..4) != Some(b"XYZ ") || t.len() < 20 {
                    return None;
                }
                Some(std::array::from_fn(|i| fixed(t, 8 + 4 * i)))
            };
            if let (Some(r), Some(g), Some(b)) = (xyz(b"rXYZ"), xyz(b"gXYZ"), xyz(b"bXYZ")) {
                let to_xyz = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
                let white = mul(to_xyz, [1.0, 1.0, 1.0]);
                let adapted = compose(adapt(white, D50), to_xyz);
                return Ok(Self::MatrixTrc {
                    xyz_d50_to_rgb: inv3(adapted),
                    curves: m.curves,
                    black_point_y,
                    intent,
                    wtpt_d50,
                });
            }
        }
        Err(Error::Unsupported(
            "ICC output profile without B2A LUT or RGB Matrix/TRC".into(),
        ))
    }

    fn encode_from_xyz_d50<S: Sample>(
        &self,
        image: &mut Image<S>,
        src_bp_y: f32,
        bpc: bool,
        control: Option<&DecodeControl>,
        to_xyz_d50: impl Fn(&[S]) -> [f32; 3],
    ) -> Result<(), Error> {
        if let Some(c) = control {
            c.check()?;
        }
        let max = image.max_value();
        let max_f = f32::from(max);
        let dst_bp_y = match self {
            Self::MatrixTrc { black_point_y, .. } | Self::Lut { black_point_y, .. } => {
                *black_point_y
            }
        };
        let apply_bpc = |xyz: [f32; 3]| -> [f32; 3] {
            if !bpc || (src_bp_y == 0.0 && dst_bp_y == 0.0) {
                return xyz;
            }
            let src_span = (1.0 - src_bp_y).max(1e-4);
            let scale = (1.0 - dst_bp_y) / src_span;
            [
                ((xyz[0] - src_bp_y * D50[0]) * scale + dst_bp_y * D50[0]).max(0.0),
                ((xyz[1] - src_bp_y) * scale + dst_bp_y).max(0.0),
                ((xyz[2] - src_bp_y * D50[2]) * scale + dst_bp_y * D50[2]).max(0.0),
            ]
        };

        match self {
            Self::MatrixTrc {
                xyz_d50_to_rgb,
                curves,
                intent,
                wtpt_d50,
                ..
            } => {
                let m = if *intent == RenderingIntent::AbsoluteColorimetric
                    && let Some(wtpt) = wtpt_d50
                {
                    compose(*xyz_d50_to_rgb, adapt(D50, *wtpt))
                } else {
                    *xyz_d50_to_rgb
                };
                for (i, px) in image.data.chunks_exact_mut(4).enumerate() {
                    if i & (CANCEL_CHECK_INTERVAL - 1) == 0
                        && let Some(c) = control
                    {
                        c.check()?;
                    }
                    let xyz = apply_bpc(to_xyz_d50(px));
                    let rgb = mul(m, xyz);
                    px[0] = S::from_u16(
                        (curves[0].invert(rgb[0]) * max_f).round().clamp(0.0, max_f) as u16,
                    );
                    px[1] = S::from_u16(
                        (curves[1].invert(rgb[1]) * max_f).round().clamp(0.0, max_f) as u16,
                    );
                    px[2] = S::from_u16(
                        (curves[2].invert(rgb[2]) * max_f).round().clamp(0.0, max_f) as u16,
                    );
                }
            }
            Self::Lut { lut, .. } => {
                for (i, px) in image.data.chunks_exact_mut(4).enumerate() {
                    if i & (CANCEL_CHECK_INTERVAL - 1) == 0
                        && let Some(c) = control
                    {
                        c.check()?;
                    }
                    let xyz = apply_bpc(to_xyz_d50(px));
                    let mut value = match lut.pcs {
                        Pcs::Xyz => [
                            (xyz[0] / MAX_ENCODEABLE_XYZ).clamp(0.0, 1.0),
                            (xyz[1] / MAX_ENCODEABLE_XYZ).clamp(0.0, 1.0),
                            (xyz[2] / MAX_ENCODEABLE_XYZ).clamp(0.0, 1.0),
                        ],
                        Pcs::Lab => {
                            let lab = xyz_to_lab(xyz);
                            if lut.lab_v2 {
                                let scale = 65280.0 / 65535.0;
                                [
                                    (lab[0] / 100.0 * scale).clamp(0.0, 1.0),
                                    ((lab[1] + 128.0) / 255.0 * scale).clamp(0.0, 1.0),
                                    ((lab[2] + 128.0) / 255.0 * scale).clamp(0.0, 1.0),
                                ]
                            } else {
                                [
                                    (lab[0] / 100.0).clamp(0.0, 1.0),
                                    ((lab[1] + 128.0) / 255.0).clamp(0.0, 1.0),
                                    ((lab[2] + 128.0) / 255.0).clamp(0.0, 1.0),
                                ]
                            }
                        }
                    };
                    for stage in &lut.stages {
                        match stage {
                            Stage::Curves3(curves) => {
                                value = std::array::from_fn(|c| curves[c].apply(value[c]));
                            }
                            Stage::Matrix { matrix, offset } => {
                                let m = mul(*matrix, value);
                                value = [m[0] + offset[0], m[1] + offset[1], m[2] + offset[2]];
                            }
                            Stage::Clut3(clut) => value = clut.apply(value),
                            Stage::Curves4(_) | Stage::Clut4(_) => {}
                        }
                    }
                    px[0] = S::from_u16((value[0] * max_f).round().clamp(0.0, max_f) as u16);
                    px[1] = S::from_u16((value[1] * max_f).round().clamp(0.0, max_f) as u16);
                    px[2] = S::from_u16((value[2] * max_f).round().clamp(0.0, max_f) as u16);
                }
            }
        }
        Ok(())
    }
}

#[cfg_attr(
    not(any(feature = "tiff", feature = "webp", feature = "png")),
    allow(dead_code)
)]
pub(crate) fn from_primaries_to_output_profile<S: Sample>(
    image: &mut Image<S>,
    primaries: u16,
    transfer: u16,
    peak_nits: Option<f32>,
    output: &OutputProfile,
    bpc: bool,
) -> Result<(), Error> {
    from_primaries_to_output_profile_controlled(
        image,
        primaries,
        transfer,
        peak_nits,
        output,
        bpc,
        default_color_threads(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn from_primaries_to_output_profile_controlled<S: Sample>(
    image: &mut Image<S>,
    primaries: u16,
    transfer: u16,
    peak_nits: Option<f32>,
    output: &OutputProfile,
    bpc: bool,
    max_threads: usize,
    control: Option<&DecodeControl>,
) -> Result<(), Error> {
    if matches!(transfer, 16 | 18) {
        from_primaries_to_controlled(
            image,
            primaries,
            transfer,
            peak_nits,
            TargetColorSpace::Srgb,
            max_threads,
            control,
        )?;
        let srgb = Profile::MatrixTrc(MatrixTrc {
            curves: [Curve::Srgb, Curve::Srgb, Curve::Srgb],
            to_xyz_d65: Some(inv3(XYZ_TO_SRGB)),
        });
        return srgb.to_output_profile_controlled(image, output, bpc, control);
    }
    let curve = transfer_curve(primaries, transfer)
        .ok_or_else(|| Error::Unsupported(format!("transfer characteristics {transfer}")))?;
    let to_srgb_m = primaries_matrix(primaries, TargetColorSpace::Srgb)
        .ok_or_else(|| Error::Unsupported(format!("colour primaries {primaries}")))?;
    let to_xyz_d50 = compose(adapt(D65, D50), compose(inv3(XYZ_TO_SRGB), to_srgb_m));
    let max_f = f32::from(image.max_value());
    let scale = 1.0 / max_f;
    output.encode_from_xyz_d50(image, 0.0, bpc, control, |px| {
        let lin = [
            curve.apply(f32::from(px[0].to_u16()) * scale),
            curve.apply(f32::from(px[1].to_u16()) * scale),
            curve.apply(f32::from(px[2].to_u16()) * scale),
        ];
        mul(to_xyz_d50, lin)
    })
}

impl MatrixTrc {
    fn parse(data: &[u8], count: usize) -> Result<Self, Error> {
        if data.get(20..24) != Some(b"XYZ ") {
            return Err(Error::Unsupported(
                "ICC profile that is not an XYZ-connected RGB profile".into(),
            ));
        }
        let xyz = |signature: &[u8; 4]| -> Option<[f32; 3]> {
            let tag = tag(data, count, signature)?;
            if tag.get(..4) != Some(b"XYZ ") {
                return None;
            }
            Some(std::array::from_fn(|i| fixed(tag, 8 + 4 * i)))
        };
        let matrix = |signature: &[u8; 4]| {
            xyz(signature).ok_or_else(|| Error::Unsupported("ICC profile without matrix".into()))
        };
        let (r, g, b) = (matrix(b"rXYZ")?, matrix(b"gXYZ")?, matrix(b"bXYZ")?);
        let to_xyz = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
        // The colourants map RGB to the profile connection space, and their sum is the white
        // that R = G = B = 1 maps to: D50 for a matrix adapted to it (the norm in v4, and in
        // many v2 profiles), the media white otherwise. Adapting from that white to D65 is what
        // a relative-colourimetric conversion does; the `wtpt` tag, which describes the media white
        // in absolute terms, is not needed for it.
        let white = mul(to_xyz, [1.0, 1.0, 1.0]);
        let to_xyz_d65 = compose(adapt(white, D65), to_xyz);

        let curve = |signature: &[u8; 4]| {
            tag(data, count, signature)
                .and_then(parse_curve)
                .ok_or_else(|| Error::Unsupported("ICC profile without tone curves".into()))
        };
        let curves = [curve(b"rTRC")?, curve(b"gTRC")?, curve(b"bTRC")?];
        Ok(Self {
            curves,
            to_xyz_d65: Some(to_xyz_d65),
        })
    }

    /// Converts the image's samples to `target` in place.
    fn to_target_controlled<S: Sample>(
        &self,
        image: &mut Image<S>,
        target: TargetColorSpace,
        max_threads: usize,
        control: Option<&DecodeControl>,
    ) -> Result<(), Error> {
        let matrix = match self.to_xyz_d65 {
            Some(to_xyz_d65) => compose(target.xyz_to_rgb(), to_xyz_d65),
            None => IDENTITY,
        };
        convert(image, matrix, target, max_threads, control, |c, x| {
            self.curves[c].apply(x)
        })
    }

    fn to_output_profile_controlled<S: Sample>(
        &self,
        image: &mut Image<S>,
        output: &OutputProfile,
        bpc: bool,
        control: Option<&DecodeControl>,
    ) -> Result<(), Error> {
        let to_xyz_d50 = match self.to_xyz_d65 {
            Some(m) => compose(adapt(D65, D50), m),
            None => compose(adapt(D65, D50), inv3(XYZ_TO_SRGB)),
        };
        let max_f = f32::from(image.max_value());
        let scale = 1.0 / max_f;
        let black_xyz = mul(
            to_xyz_d50,
            [
                self.curves[0].apply(0.0),
                self.curves[1].apply(0.0),
                self.curves[2].apply(0.0),
            ],
        );
        output.encode_from_xyz_d50(image, black_xyz[1].clamp(0.0, 0.5), bpc, control, |px| {
            let lin = [
                self.curves[0].apply(f32::from(px[0].to_u16()) * scale),
                self.curves[1].apply(f32::from(px[1].to_u16()) * scale),
                self.curves[2].apply(f32::from(px[2].to_u16()) * scale),
            ];
            mul(to_xyz_d50, lin)
        })
    }
}

/// The profile connection space of a LUT-based profile.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pcs {
    Xyz,
    Lab,
}

/// A parsed LUT-based RGB, CMYK or Lab profile, from device values to the connection space.
pub(crate) struct LutProfile {
    /// Expected number of device input channels (`3` for RGB/Lab, `4` for CMYK).
    input_channels: usize,
    /// The LUT stages, in execution order.
    stages: Vec<Stage>,
    pcs: Pcs,
    /// `lut16` tags (and pre-v4 direct Lab) with a Lab connection space use the legacy v2 Lab encoding.
    lab_v2: bool,
}

impl LutProfile {
    /// Converts the image's samples to `target` in place.
    fn to_target_controlled<S: Sample>(
        &self,
        image: &mut Image<S>,
        target: TargetColorSpace,
        control: Option<&DecodeControl>,
    ) -> Result<(), Error> {
        if let Some(c) = control {
            c.check()?;
        }
        let max = image.max_value();
        let scale = 1.0 / f32::from(max);
        let encode = TargetEncoder::new(max, target);
        // The PCS is D50; sRGB, Display P3, Rec. 2020, and Adobe RGB are D65.
        let to_target = compose(target.xyz_to_rgb(), adapt(D50, D65));
        let is_cmyk = self.input_channels == 4;

        for (i, pixel) in image.data.chunks_exact_mut(4).enumerate() {
            if i & (CANCEL_CHECK_INTERVAL - 1) == 0
                && let Some(c) = control
            {
                c.check()?;
            }
            let mut v4 = [
                f32::from(pixel[0].to_u16()) * scale,
                f32::from(pixel[1].to_u16()) * scale,
                f32::from(pixel[2].to_u16()) * scale,
                f32::from(pixel[3].to_u16()) * scale,
            ];
            let mut value = [v4[0], v4[1], v4[2]];
            for stage in &self.stages {
                match stage {
                    Stage::Curves4(curves) => {
                        for (v, curve) in v4.iter_mut().zip(curves) {
                            *v = curve.apply(*v);
                        }
                    }
                    Stage::Clut4(clut) => value = clut.apply(v4),
                    Stage::Curves3(curves) => {
                        for (v, curve) in value.iter_mut().zip(curves) {
                            *v = curve.apply(*v);
                        }
                    }
                    Stage::Matrix { matrix, offset } => {
                        let mixed = mul(*matrix, value);
                        value = [
                            mixed[0] + offset[0],
                            mixed[1] + offset[1],
                            mixed[2] + offset[2],
                        ];
                    }
                    Stage::Clut3(clut) => value = clut.apply(value),
                }
            }
            let linear = mul(to_target, self.pcs_to_xyz(value));
            pixel[0] = S::from_u16(encode.encode(linear[0]));
            pixel[1] = S::from_u16(encode.encode(linear[1]));
            pixel[2] = S::from_u16(encode.encode(linear[2]));
            if is_cmyk {
                // Slot 3 carried the K channel rather than alpha; emit opaque output.
                pixel[3] = S::from_u16(max);
            }
        }
        if is_cmyk {
            image.has_alpha = false;
        }
        Ok(())
    }

    /// Decodes a PCS value from the LUT's normalized encoding.
    fn pcs_to_xyz(&self, value: [f32; 3]) -> [f32; 3] {
        match self.pcs {
            Pcs::Xyz => [
                value[0] * MAX_ENCODEABLE_XYZ,
                value[1] * MAX_ENCODEABLE_XYZ,
                value[2] * MAX_ENCODEABLE_XYZ,
            ],
            Pcs::Lab => {
                let value = if self.lab_v2 {
                    // A v2 lut16 encodes L* over 0..65280 and a*/b* over 0..65535.
                    let scale = 65535.0 / 65280.0;
                    [value[0] * scale, value[1] * scale, value[2] * scale]
                } else {
                    value
                };
                lab_to_xyz([
                    value[0] * 100.0,
                    value[1] * 255.0 - 128.0,
                    value[2] * 255.0 - 128.0,
                ])
            }
        }
    }
}

/// One stage of a LUT-based transform.
enum Stage {
    /// Three per-channel curves.
    Curves3([Curve; 3]),
    /// Four per-channel input curves (CMYK).
    Curves4([Curve; 4]),
    /// A 3×3 matrix, optionally with an offset.
    Matrix {
        matrix: [[f32; 3]; 3],
        offset: [f32; 3],
    },
    /// A three-dimensional lookup table.
    Clut3(Clut),
    /// A four-dimensional lookup table (CMYK to PCS).
    Clut4(Clut4),
}

fn curves_stage(curves: Vec<Curve>) -> Result<Stage, Error> {
    match curves.len() {
        3 => Ok(Stage::Curves3(
            curves.try_into().map_err(|_| malformed_lut())?,
        )),
        4 => Ok(Stage::Curves4(
            curves.try_into().map_err(|_| malformed_lut())?,
        )),
        _ => Err(malformed_lut()),
    }
}

/// Tetrahedral interpolation over three axes indexed by `at(i, j, k, channel)`.
fn eval_tetrahedral(
    grid: [usize; 3],
    value: [f32; 3],
    at: impl Fn(usize, usize, usize, usize) -> f32,
) -> [f32; 3] {
    let [g0, g1, g2] = grid;
    let position = [
        value[0].clamp(0.0, 1.0) * (g0 - 1) as f32,
        value[1].clamp(0.0, 1.0) * (g1 - 1) as f32,
        value[2].clamp(0.0, 1.0) * (g2 - 1) as f32,
    ];
    // The low corner is clamped one short of the end so that a position of exactly 1.0
    // still has a cell, with a fraction of 1.0.
    let low = [
        (position[0].floor() as usize).min(g0 - 2),
        (position[1].floor() as usize).min(g1 - 2),
        (position[2].floor() as usize).min(g2 - 2),
    ];
    let high = [
        (low[0] + 1).min(g0 - 1),
        (low[1] + 1).min(g1 - 1),
        (low[2] + 1).min(g2 - 1),
    ];
    let fraction = [
        position[0] - low[0] as f32,
        position[1] - low[1] as f32,
        position[2] - low[2] as f32,
    ];
    let [rx, ry, rz] = fraction;
    let (x0, y0, z0) = (low[0], low[1], low[2]);
    let (x1, y1, z1) = (high[0], high[1], high[2]);
    let mut out = [0.0f32; 3];
    for (c, channel) in out.iter_mut().enumerate() {
        let c0 = at(x0, y0, z0, c);
        let (c1, c2, c3) = if rx >= ry && ry >= rz {
            (
                at(x1, y0, z0, c) - c0,
                at(x1, y1, z0, c) - at(x1, y0, z0, c),
                at(x1, y1, z1, c) - at(x1, y1, z0, c),
            )
        } else if rx >= rz && rz >= ry {
            (
                at(x1, y0, z0, c) - c0,
                at(x1, y1, z1, c) - at(x1, y0, z1, c),
                at(x1, y0, z1, c) - at(x1, y0, z0, c),
            )
        } else if rz >= rx && rx >= ry {
            (
                at(x1, y0, z1, c) - at(x0, y0, z1, c),
                at(x1, y1, z1, c) - at(x1, y0, z1, c),
                at(x0, y0, z1, c) - c0,
            )
        } else if ry >= rx && rx >= rz {
            (
                at(x1, y1, z0, c) - at(x0, y1, z0, c),
                at(x0, y1, z0, c) - c0,
                at(x1, y1, z1, c) - at(x1, y1, z0, c),
            )
        } else if ry >= rz && rz >= rx {
            (
                at(x1, y1, z1, c) - at(x0, y1, z1, c),
                at(x0, y1, z0, c) - c0,
                at(x0, y1, z1, c) - at(x0, y1, z0, c),
            )
        } else if rz >= ry && ry >= rx {
            (
                at(x1, y1, z1, c) - at(x0, y1, z1, c),
                at(x0, y1, z1, c) - at(x0, y0, z1, c),
                at(x0, y0, z1, c) - c0,
            )
        } else {
            (0.0, 0.0, 0.0)
        };
        *channel = c0 + c1 * rx + c2 * ry + c3 * rz;
    }
    out
}

/// A three-dimensional CLUT: the first input channel varies slowest, and the three output
/// values of a grid point are consecutive.
struct Clut {
    grid: [usize; 3],
    values: Vec<f32>,
}

impl Clut {
    /// Tetrahedral interpolation, as littleCMS and printer profiles use: unlike trilinear
    /// interpolation it does not shift neutrals on a coarsely sampled CLUT.
    fn apply(&self, value: [f32; 3]) -> [f32; 3] {
        let [_, g1, g2] = self.grid;
        eval_tetrahedral(self.grid, value, |i, j, k, c| {
            self.values[((i * g1 + j) * g2 + k) * 3 + c]
        })
    }
}

/// A four-dimensional CLUT (CMYK to three-channel PCS): the first input channel varies slowest.
struct Clut4 {
    grid: [usize; 4],
    values: Vec<f32>,
}

impl Clut4 {
    /// 3D tetrahedral interpolation on `(c, m, y)` at adjacent K slices, blended along `k`.
    fn apply(&self, value: [f32; 4]) -> [f32; 3] {
        let [g0, g1, g2, g3] = self.grid;
        let pk = value[3].clamp(0.0, 1.0) * (g3 - 1) as f32;
        let k0 = (pk.floor() as usize).min(g3 - 2);
        let k1 = (k0 + 1).min(g3 - 1);
        let rk = pk - k0 as f32;
        let v0 = eval_tetrahedral(
            [g0, g1, g2],
            [value[0], value[1], value[2]],
            |i, j, l, c| self.values[(((i * g1 + j) * g2 + l) * g3 + k0) * 3 + c],
        );
        let v1 = eval_tetrahedral(
            [g0, g1, g2],
            [value[0], value[1], value[2]],
            |i, j, l, c| self.values[(((i * g1 + j) * g2 + l) * g3 + k1) * 3 + c],
        );
        [
            v0[0] + (v1[0] - v0[0]) * rk,
            v0[1] + (v1[1] - v0[1]) * rk,
            v0[2] + (v1[2] - v0[2]) * rk,
        ]
    }
}

impl LutProfile {
    /// Converts a PCS value to XYZ, used by `to_output_profile`.
    fn eval_to_xyz_d50(&self, px: &[impl Sample], scale: f32) -> [f32; 3] {
        let mut v4 = [
            f32::from(px[0].to_u16()) * scale,
            f32::from(px[1].to_u16()) * scale,
            f32::from(px[2].to_u16()) * scale,
            f32::from(px[3].to_u16()) * scale,
        ];
        let mut value = [v4[0], v4[1], v4[2]];
        for stage in &self.stages {
            match stage {
                Stage::Curves4(curves) => {
                    for (v, curve) in v4.iter_mut().zip(curves) {
                        *v = curve.apply(*v);
                    }
                }
                Stage::Clut4(clut) => value = clut.apply(v4),
                Stage::Curves3(curves) => {
                    for (v, curve) in value.iter_mut().zip(curves) {
                        *v = curve.apply(*v);
                    }
                }
                Stage::Matrix { matrix, offset } => {
                    let mixed = mul(*matrix, value);
                    value = [
                        mixed[0] + offset[0],
                        mixed[1] + offset[1],
                        mixed[2] + offset[2],
                    ];
                }
                Stage::Clut3(clut) => value = clut.apply(value),
            }
        }
        self.pcs_to_xyz(value)
    }

    fn to_output_profile_controlled<S: Sample>(
        &self,
        image: &mut Image<S>,
        output: &OutputProfile,
        bpc: bool,
        control: Option<&DecodeControl>,
    ) -> Result<(), Error> {
        let scale = 1.0 / f32::from(image.max_value());
        let is_cmyk = self.input_channels == 4;
        output.encode_from_xyz_d50(image, 0.0, bpc, control, |px| {
            self.eval_to_xyz_d50(px, scale)
        })?;
        if is_cmyk {
            image.has_alpha = false;
        }
        Ok(())
    }
}

/// Converts a PCS value from XYZ (D50) to Lab.
fn xyz_to_lab(xyz: [f32; 3]) -> [f32; 3] {
    let f = |t: f32| {
        const EPSILON: f32 = 216.0 / 24389.0;
        const KAPPA: f32 = 24389.0 / 27.0;
        if t > EPSILON {
            t.cbrt()
        } else {
            (KAPPA * t + 16.0) / 116.0
        }
    };
    let fx = f(xyz[0] / D50[0]);
    let fy = f(xyz[1] / D50[1]);
    let fz = f(xyz[2] / D50[2]);
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

/// Converts a Lab colour (D50) to XYZ.
fn lab_to_xyz([l, a, b]: [f32; 3]) -> [f32; 3] {
    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    let inverse = |t: f32| {
        const DELTA: f32 = 6.0 / 29.0;
        if t > DELTA {
            t * t * t
        } else {
            3.0 * DELTA * DELTA * (t - 4.0 / 29.0)
        }
    };
    [
        inverse(fx) * D50[0],
        inverse(fy) * D50[1],
        inverse(fz) * D50[2],
    ]
}

/// Parses an `A2B` tag into a transform to the connection space `pcs`.
fn parse_lut(tag: &[u8], pcs: Pcs, expected_inputs: usize) -> Result<LutProfile, Error> {
    match tag.get(..4) {
        Some(b"mft1") => parse_lut8(tag, pcs, expected_inputs),
        Some(b"mft2") => parse_lut16(tag, pcs, expected_inputs),
        Some(b"mAB ") => parse_lut_a_to_b(tag, pcs, expected_inputs),
        _ => Err(Error::Unsupported(
            "ICC profile with an unsupported LUT type".into(),
        )),
    }
}

/// Parses a `B2A` tag into a transform from the connection space `pcs` (3 channels) to device.
fn parse_output_lut(tag: &[u8], pcs: Pcs) -> Result<LutProfile, Error> {
    match tag.get(..4) {
        Some(b"mft1") => parse_lut8(tag, pcs, 3),
        Some(b"mft2") => parse_lut16(tag, pcs, 3),
        Some(b"mBA ") => parse_lut_b_to_a(tag, pcs),
        _ => Err(Error::Unsupported(
            "ICC output profile with an unsupported B2A LUT type".into(),
        )),
    }
}

/// Parses a `lutBtoA` (`mBA `) tag: B curves, matrix, M curves, CLUT, A curves.
fn parse_lut_b_to_a(tag: &[u8], pcs: Pcs) -> Result<LutProfile, Error> {
    if tag.len() < 32 {
        return Err(malformed_lut());
    }
    let (input, output) = (usize::from(tag[8]), usize::from(tag[9]));
    if input != 3 || !matches!(output, 3 | 4) {
        return Err(Error::Unsupported(
            "ICC B2A LUT with an unsupported channel count".into(),
        ));
    }
    let offset_b = u32_at(tag, 12).ok_or_else(malformed_lut)? as usize;
    let offset_matrix = u32_at(tag, 16).ok_or_else(malformed_lut)? as usize;
    let offset_m = u32_at(tag, 20).ok_or_else(malformed_lut)? as usize;
    let offset_c = u32_at(tag, 24).ok_or_else(malformed_lut)? as usize;
    let offset_a = u32_at(tag, 28).ok_or_else(malformed_lut)? as usize;

    let mut stages = Vec::with_capacity(5);
    if offset_b != 0 {
        stages.push(curves_stage(curve_set(tag, offset_b, 3)?)?);
    }
    if offset_matrix != 0 {
        let (matrix, offset) = matrix_and_offset_at(tag, offset_matrix)?;
        stages.push(Stage::Matrix { matrix, offset });
    }
    if offset_m != 0 {
        stages.push(curves_stage(curve_set(tag, offset_m, 3)?)?);
    }
    if offset_c != 0 {
        stages.push(clut_a_to_b(tag, offset_c, 3, output)?);
    }
    if offset_a != 0 {
        stages.push(curves_stage(curve_set(tag, offset_a, output)?)?);
    }
    if stages.is_empty() {
        return Err(malformed_lut());
    }
    Ok(LutProfile {
        input_channels: 3,
        stages,
        pcs,
        lab_v2: false,
    })
}

fn malformed_lut() -> Error {
    Error::Unsupported("malformed LUT in ICC profile".into())
}

/// Parses a `lut8` (`mft1`) tag: matrix, input tables, CLUT, output tables.
fn parse_lut8(tag: &[u8], pcs: Pcs, expected_inputs: usize) -> Result<LutProfile, Error> {
    if tag.len() < 48 {
        return Err(malformed_lut());
    }
    let (input, output, grid) = (usize::from(tag[8]), tag[9], usize::from(tag[10]));
    if input != expected_inputs || output != 3 {
        return Err(Error::Unsupported(
            "ICC LUT with an unsupported channel count".into(),
        ));
    }
    if grid == 1 || (expected_inputs == 4 && grid == 0) {
        return Err(malformed_lut());
    }
    let matrix = matrix_at(tag, 12)?;
    let mut offset = 48;
    let input_curves = curves_u8(tag, &mut offset, expected_inputs)?;
    // The specification leaves the 8-bit PCSXYZ encoding implementation-specific. Follow
    // littleCMS: the CLUT bytes are the PCS XYZ values normalised over `MAX_ENCODEABLE_XYZ`.
    let clut = if grid == 0 {
        None
    } else if expected_inputs == 4 {
        Some(Stage::Clut4(Clut4 {
            grid: [grid; 4],
            values: clut_u8_values(tag, &mut offset, &[grid; 4], 3)?,
        }))
    } else {
        Some(Stage::Clut3(Clut {
            grid: [grid; 3],
            values: clut_u8_values(tag, &mut offset, &[grid; 3], 3)?,
        }))
    };
    let output_curves = curves_u8(tag, &mut offset, 3)?;
    let mut stages = Vec::with_capacity(4);
    if expected_inputs == 3 && matrix != IDENTITY {
        stages.push(Stage::Matrix {
            matrix,
            offset: [0.0; 3],
        });
    }
    stages.push(curves_stage(input_curves)?);
    if let Some(clut) = clut {
        stages.push(clut);
    }
    stages.push(curves_stage(output_curves)?);
    Ok(LutProfile {
        input_channels: expected_inputs,
        stages,
        pcs,
        lab_v2: false,
    })
}

/// Parses a `lut16` (`mft2`) tag: matrix, input tables, CLUT, output tables.
fn parse_lut16(tag: &[u8], pcs: Pcs, expected_inputs: usize) -> Result<LutProfile, Error> {
    if tag.len() < 52 {
        return Err(malformed_lut());
    }
    let (input, output, grid) = (usize::from(tag[8]), tag[9], usize::from(tag[10]));
    if input != expected_inputs || output != 3 {
        return Err(Error::Unsupported(
            "ICC LUT with an unsupported channel count".into(),
        ));
    }
    if grid == 1 || (expected_inputs == 4 && grid == 0) {
        return Err(malformed_lut());
    }
    let matrix = matrix_at(tag, 12)?;
    let input_entries = usize::from(u16_at(tag, 48).ok_or_else(malformed_lut)?);
    let output_entries = usize::from(u16_at(tag, 50).ok_or_else(malformed_lut)?);
    let mut offset = 52;
    let input_curves = curves_u16(tag, &mut offset, expected_inputs, input_entries)?;
    let clut = if grid == 0 {
        None
    } else if expected_inputs == 4 {
        Some(Stage::Clut4(Clut4 {
            grid: [grid; 4],
            values: clut_u16_values(tag, &mut offset, &[grid; 4], 3)?,
        }))
    } else {
        Some(Stage::Clut3(Clut {
            grid: [grid; 3],
            values: clut_u16_values(tag, &mut offset, &[grid; 3], 3)?,
        }))
    };
    let output_curves = curves_u16(tag, &mut offset, 3, output_entries)?;
    let mut stages = Vec::with_capacity(4);
    if expected_inputs == 3 && matrix != IDENTITY {
        stages.push(Stage::Matrix {
            matrix,
            offset: [0.0; 3],
        });
    }
    stages.push(curves_stage(input_curves)?);
    if let Some(clut) = clut {
        stages.push(clut);
    }
    stages.push(curves_stage(output_curves)?);
    Ok(LutProfile {
        input_channels: expected_inputs,
        stages,
        pcs,
        // A `lut16` tag with a Lab PCS uses the legacy v2 Lab encoding, as littleCMS reads it.
        lab_v2: pcs == Pcs::Lab,
    })
}

/// Parses a `lutAtoB` (`mAB `) tag: A curves, CLUT, M curves, matrix, B curves.
fn parse_lut_a_to_b(tag: &[u8], pcs: Pcs, expected_inputs: usize) -> Result<LutProfile, Error> {
    if tag.len() < 32 {
        return Err(malformed_lut());
    }
    let (input, output) = (usize::from(tag[8]), tag[9]);
    if input != expected_inputs || output != 3 {
        return Err(Error::Unsupported(
            "ICC LUT with an unsupported channel count".into(),
        ));
    }
    let offset_b = u32_at(tag, 12).ok_or_else(malformed_lut)? as usize;
    let offset_matrix = u32_at(tag, 16).ok_or_else(malformed_lut)? as usize;
    let offset_m = u32_at(tag, 20).ok_or_else(malformed_lut)? as usize;
    let offset_c = u32_at(tag, 24).ok_or_else(malformed_lut)? as usize;
    let offset_a = u32_at(tag, 28).ok_or_else(malformed_lut)? as usize;

    if expected_inputs == 4 && offset_c == 0 {
        return Err(malformed_lut());
    }

    let mut stages = Vec::with_capacity(5);
    if offset_a != 0 {
        stages.push(curves_stage(curve_set(tag, offset_a, expected_inputs)?)?);
    }
    if offset_c != 0 {
        stages.push(clut_a_to_b(tag, offset_c, expected_inputs, 3)?);
    }
    if offset_m != 0 {
        stages.push(curves_stage(curve_set(tag, offset_m, 3)?)?);
    }
    if offset_matrix != 0 {
        let (matrix, offset) = matrix_and_offset_at(tag, offset_matrix)?;
        stages.push(Stage::Matrix { matrix, offset });
    }
    if offset_b != 0 {
        stages.push(curves_stage(curve_set(tag, offset_b, 3)?)?);
    }
    if stages.is_empty() {
        return Err(malformed_lut());
    }
    Ok(LutProfile {
        input_channels: expected_inputs,
        stages,
        pcs,
        lab_v2: false,
    })
}

/// The number of `f32` values in a CLUT, with a cap against malicious profiles.
fn clut_len(grid: &[usize], outputs: usize) -> Result<usize, Error> {
    let points = grid
        .iter()
        .try_fold(1usize, |product, &g| product.checked_mul(g))
        .ok_or_else(malformed_lut)?;
    let count = points.checked_mul(outputs).ok_or_else(malformed_lut)?;
    if count > (1 << 23) {
        return Err(Error::Unsupported("ICC CLUT that is too large".into()));
    }
    Ok(count)
}

fn matrix_at(data: &[u8], offset: usize) -> Result<[[f32; 3]; 3], Error> {
    let mut matrix = [[0.0; 3]; 3];
    for (i, row) in matrix.iter_mut().enumerate() {
        for (j, value) in row.iter_mut().enumerate() {
            let at = offset
                .checked_add(4 * (3 * i + j))
                .ok_or_else(malformed_lut)?;
            *value = fixed_at(data, at).ok_or_else(malformed_lut)?;
        }
    }
    Ok(matrix)
}

fn matrix_and_offset_at(data: &[u8], offset: usize) -> Result<([[f32; 3]; 3], [f32; 3]), Error> {
    let matrix = matrix_at(data, offset)?;
    let offset = [
        fixed_at(data, offset.checked_add(36).ok_or_else(malformed_lut)?)
            .ok_or_else(malformed_lut)?,
        fixed_at(data, offset.checked_add(40).ok_or_else(malformed_lut)?)
            .ok_or_else(malformed_lut)?,
        fixed_at(data, offset.checked_add(44).ok_or_else(malformed_lut)?)
            .ok_or_else(malformed_lut)?,
    ];
    Ok((matrix, offset))
}

/// Reads `channels` 256-entry byte tables.
fn curves_u8(data: &[u8], offset: &mut usize, channels: usize) -> Result<Vec<Curve>, Error> {
    let mut curves = Vec::with_capacity(channels);
    for _ in 0..channels {
        let end = (*offset).checked_add(256).ok_or_else(malformed_lut)?;
        let bytes = data.get(*offset..end).ok_or_else(malformed_lut)?;
        *offset = end;
        curves.push(Curve::Sampled(
            bytes.iter().map(|&v| f32::from(v) / 255.0).collect(),
        ));
    }
    Ok(curves)
}

/// Reads `channels` `entries`-entry 16-bit tables.
fn curves_u16(
    data: &[u8],
    offset: &mut usize,
    channels: usize,
    entries: usize,
) -> Result<Vec<Curve>, Error> {
    if entries == 0 {
        return Ok(vec![Curve::Identity; channels]);
    }
    if entries < 2 {
        return Err(malformed_lut());
    }
    let mut curves = Vec::with_capacity(channels);
    for _ in 0..channels {
        let mut values = Vec::with_capacity(entries);
        for _ in 0..entries {
            let value = u16_at(data, *offset).ok_or_else(malformed_lut)?;
            *offset += 2;
            values.push(f32::from(value) / 65535.0);
        }
        curves.push(Curve::Sampled(values));
    }
    Ok(curves)
}

fn clut_u8_values(
    data: &[u8],
    offset: &mut usize,
    grid: &[usize],
    outputs: usize,
) -> Result<Vec<f32>, Error> {
    let count = clut_len(grid, outputs)?;
    let end = (*offset).checked_add(count).ok_or_else(malformed_lut)?;
    let bytes = data.get(*offset..end).ok_or_else(malformed_lut)?;
    *offset = end;
    Ok(bytes.iter().map(|&v| f32::from(v) / 255.0).collect())
}

fn clut_u16_values(
    data: &[u8],
    offset: &mut usize,
    grid: &[usize],
    outputs: usize,
) -> Result<Vec<f32>, Error> {
    let count = clut_len(grid, outputs)?;
    let end = (*offset)
        .checked_add(count.checked_mul(2).ok_or_else(malformed_lut)?)
        .ok_or_else(malformed_lut)?;
    let bytes = data.get(*offset..end).ok_or_else(malformed_lut)?;
    *offset = end;
    Ok(bytes
        .chunks_exact(2)
        .map(|pair| f32::from(u16::from_be_bytes([pair[0], pair[1]])) / 65535.0)
        .collect())
}

fn clut_a_to_b(data: &[u8], offset: usize, inputs: usize, outputs: usize) -> Result<Stage, Error> {
    let start = offset.checked_add(20).ok_or_else(malformed_lut)?;
    let header = data.get(offset..start).ok_or_else(malformed_lut)?;
    let grid: Vec<usize> = header[..inputs].iter().map(|&g| usize::from(g)).collect();
    if grid.iter().any(|&g| g < 2) {
        return Err(malformed_lut());
    }
    let precision = header[16];
    let mut pos = start;
    let values = match precision {
        1 => clut_u8_values(data, &mut pos, &grid, outputs)?,
        2 => clut_u16_values(data, &mut pos, &grid, outputs)?,
        _ => {
            return Err(Error::Unsupported(
                "ICC CLUT with an unknown precision".into(),
            ));
        }
    };
    if inputs == 4 {
        Ok(Stage::Clut4(Clut4 {
            grid: grid.try_into().map_err(|_| malformed_lut())?,
            values,
        }))
    } else {
        Ok(Stage::Clut3(Clut {
            grid: grid.try_into().map_err(|_| malformed_lut())?,
            values,
        }))
    }
}

/// Reads `channels` embedded `curv`/`para` curves, each padded to a four-byte boundary.
fn curve_set(data: &[u8], offset: usize, channels: usize) -> Result<Vec<Curve>, Error> {
    let mut at = offset;
    let mut curves = Vec::with_capacity(channels);
    for _ in 0..channels {
        let (curve, size) = parse_curve_at(data, at).ok_or_else(malformed_lut)?;
        curves.push(curve);
        at = at
            .checked_add(size)
            .and_then(|end| end.checked_add(3))
            .ok_or_else(malformed_lut)?
            & !3;
    }
    Ok(curves)
}

/// The data of a tag, or `None` if absent or out of bounds.
fn tag<'a>(data: &'a [u8], count: usize, signature: &[u8; 4]) -> Option<&'a [u8]> {
    for k in 0..count {
        let entry = 132 + 12 * k;
        if data.get(entry..entry + 4)? != signature {
            continue;
        }
        let offset = u32::from_be_bytes(data.get(entry + 4..entry + 8)?.try_into().ok()?) as usize;
        let size = u32::from_be_bytes(data.get(entry + 8..entry + 12)?.try_into().ok()?) as usize;
        return data.get(offset..offset.checked_add(size)?);
    }
    None
}

/// A big-endian `u16` at `offset`, or `None` if out of bounds.
fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    Some(u16::from_be_bytes(data.get(offset..end)?.try_into().ok()?))
}

/// A big-endian `u32` at `offset`, or `None` if out of bounds.
fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    Some(u32::from_be_bytes(data.get(offset..end)?.try_into().ok()?))
}

/// An `s15Fixed16Number` at `offset`, or `None` if out of bounds.
fn fixed_at(data: &[u8], offset: usize) -> Option<f32> {
    let end = offset.checked_add(4)?;
    let value = i32::from_be_bytes(data.get(offset..end)?.try_into().ok()?);
    Some(value as f32 / 65536.0)
}

/// An `s15Fixed16Number` at `offset`, zero when out of bounds (for tags where the parameter
/// count is known).
fn fixed(data: &[u8], offset: usize) -> f32 {
    fixed_at(data, offset).unwrap_or(0.0)
}

/// Parses the `curv` or `para` tag at `offset`, returning the curve and the number of bytes it
/// occupies, without alignment padding.
fn parse_curve_at(data: &[u8], offset: usize) -> Option<(Curve, usize)> {
    let data = data.get(offset..)?;
    if data.len() < 12 {
        return None;
    }
    match data.get(..4)? {
        b"curv" => {
            let count = u32::from_be_bytes(data.get(8..12)?.try_into().ok()?) as usize;
            match count {
                0 => Some((Curve::Identity, 12)),
                1 => {
                    let gamma = u16::from_be_bytes(data.get(12..14)?.try_into().ok()?);
                    Some((Curve::Gamma(gamma as f32 / 256.0), 14))
                }
                n => {
                    if n > (data.len() - 12) / 2 {
                        return None;
                    }
                    let values = (0..n)
                        .map(|i| {
                            let v = u16::from_be_bytes(
                                data.get(12 + 2 * i..14 + 2 * i)?.try_into().ok()?,
                            );
                            Some(v as f32 / 65535.0)
                        })
                        .collect::<Option<Vec<f32>>>()?;
                    Some((Curve::Sampled(values), 12 + 2 * n))
                }
            }
        }
        b"para" => {
            let function = u16::from_be_bytes(data.get(8..10)?.try_into().ok()?);
            let count = match function {
                0 => 1,
                1 => 3,
                2 => 4,
                3 => 5,
                4 => 7,
                _ => return None,
            };
            let mut params = [0.0f32; 7];
            for (i, p) in params.iter_mut().take(count).enumerate() {
                *p = fixed_at(data, 12 + 4 * i)?;
            }
            Some((Curve::Parametric { function, params }, 12 + 4 * count))
        }
        _ => None,
    }
}

/// Parses a `curv` or `para` tag.
fn parse_curve(data: &[u8]) -> Option<Curve> {
    parse_curve_at(data, 0).map(|(curve, _)| curve)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Display P3 colourants adapted to D50, as phones and cameras write them: the columns
    /// are the rXYZ, gXYZ and bXYZ tags.
    const P3: [[f32; 3]; 3] = [
        [0.515_076, 0.291_946, 0.157_181],
        [0.241_165, 0.692_230, 0.066_589],
        [-0.001_053, 0.041_885, 0.784_546],
    ];

    /// The `para` type 3 tag of the sRGB curve (`g`, `a`, `b`, `c`, `d`).
    fn para3() -> Vec<u8> {
        let mut out = b"para\0\0\0\0\0\x03\0\0".to_vec();
        for value in [2.4f32, 1.0 / 1.055, 0.055 / 1.055, 0.077_399, 0.040_45] {
            out.extend_from_slice(&((value * 65536.0) as i32).to_be_bytes());
        }
        out
    }

    /// Builds a minimal matrix/TRC ICC profile in memory. `white` is written as the `wtpt` tag;
    /// the conversion ignores it (the colourants' sum is what matters).
    fn profile(columns: [[f32; 3]; 3], white: [f32; 3], curve: &[u8]) -> Vec<u8> {
        profile_with_tags(columns, white, curve, &[])
    }

    /// Like [`profile`], with extra tags appended to the table.
    fn profile_with_tags(
        columns: [[f32; 3]; 3],
        white: [f32; 3],
        curve: &[u8],
        extra: &[(&[u8; 4], Vec<u8>)],
    ) -> Vec<u8> {
        let xyz = |v: [f32; 3]| {
            let mut out = b"XYZ \0\0\0\0".to_vec();
            for value in v {
                out.extend_from_slice(&((value * 65536.0) as i32).to_be_bytes());
            }
            out
        };
        // Columns hold the colourant vectors: tag data is each column transposed back.
        let mut tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"wtpt", xyz(white)),
            (b"rXYZ", xyz([columns[0][0], columns[1][0], columns[2][0]])),
            (b"gXYZ", xyz([columns[0][1], columns[1][1], columns[2][1]])),
            (b"bXYZ", xyz([columns[0][2], columns[1][2], columns[2][2]])),
            (b"rTRC", curve.to_vec()),
            (b"gTRC", curve.to_vec()),
            (b"bTRC", curve.to_vec()),
        ];
        tags.extend_from_slice(extra);
        let mut header = vec![0u8; 128];
        header[16..20].copy_from_slice(b"RGB ");
        header[20..24].copy_from_slice(b"XYZ ");
        header[36..40].copy_from_slice(b"acsp");
        let mut out = header;
        out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
        let mut offset = 132 + 12 * tags.len();
        for (signature, data) in &tags {
            out.extend_from_slice(*signature);
            out.extend_from_slice(&(offset as u32).to_be_bytes());
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += data.len();
        }
        for (_, data) in &tags {
            out.extend_from_slice(data);
        }
        out
    }

    fn image(bit_depth: u8, pixels: &[[u16; 3]]) -> Image {
        let mut data = Vec::with_capacity(pixels.len() * 4);
        for p in pixels {
            data.extend_from_slice(&[p[0], p[1], p[2], 65535]);
        }
        Image::new(pixels.len() as u32, 1, bit_depth, false, data)
    }

    /// A big-endian `s15Fixed16Number`.
    fn s15(value: f32) -> [u8; 4] {
        ((value * 65536.0) as i32).to_be_bytes()
    }

    /// An ICC `XYZ ` tag.
    fn xyz_tag(value: [f32; 3]) -> Vec<u8> {
        let mut out = b"XYZ \0\0\0\0".to_vec();
        for v in value {
            out.extend_from_slice(&s15(v));
        }
        out
    }

    /// A minimal `desc` tag: the ASCII name, then empty Unicode and ScriptCode fields.
    fn desc_tag(text: &str) -> Vec<u8> {
        let mut out = b"desc\0\0\0\0".to_vec();
        out.extend_from_slice(&(text.len() as u32 + 1).to_be_bytes());
        out.extend_from_slice(text.as_bytes());
        out.push(0);
        out.extend_from_slice(&0u32.to_be_bytes()); // Unicode language code
        out.extend_from_slice(&0u32.to_be_bytes()); // Unicode count
        out.extend_from_slice(&0u16.to_be_bytes()); // ScriptCode code
        out.push(0); // ScriptCode count
        out.extend_from_slice(&[0u8; 67]); // ScriptCode string
        out
    }

    /// A `text` tag.
    fn text_tag(text: &str) -> Vec<u8> {
        let mut out = b"text\0\0\0\0".to_vec();
        out.extend_from_slice(text.as_bytes());
        out.push(0);
        out
    }

    /// Builds an RGB ICC profile with `tags`, version `(major, minor)`, and the given PCS.
    /// Tag data is padded to the four-byte boundary the format requires.
    fn icc_profile(version: (u8, u8), pcs: &[u8; 4], tags: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let padded: Vec<Vec<u8>> = tags
            .iter()
            .map(|(_, data)| {
                let mut data = data.clone();
                while data.len() % 4 != 0 {
                    data.push(0);
                }
                data
            })
            .collect();
        let mut out = vec![0u8; 128];
        out[4..8].copy_from_slice(b"lcms");
        out[8] = version.0;
        out[9] = version.1 << 4;
        out[12..16].copy_from_slice(b"mntr");
        out[16..20].copy_from_slice(b"RGB ");
        out[20..24].copy_from_slice(pcs);
        out[36..40].copy_from_slice(b"acsp");
        for (i, v) in [0.9642f32, 1.0, 0.8249].iter().enumerate() {
            out[68 + 4 * i..72 + 4 * i].copy_from_slice(&s15(*v));
        }
        out[80..84].copy_from_slice(b"lcms");
        out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
        let mut offset = 132 + 12 * tags.len();
        for ((signature, _), data) in tags.iter().zip(&padded) {
            out.extend_from_slice(*signature);
            out.extend_from_slice(&(offset as u32).to_be_bytes());
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += data.len();
        }
        for data in &padded {
            out.extend_from_slice(data);
        }
        let size = out.len() as u32;
        out[..4].copy_from_slice(&size.to_be_bytes());
        out
    }

    /// An RGB profile with the usual descriptive tags plus the supplied LUT tables.
    fn lut_profile(version: (u8, u8), pcs: &[u8; 4], tables: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"desc", desc_tag("heifer LUT test")),
            (b"wtpt", xyz_tag([0.9642, 1.0, 0.8249])),
            (b"cprt", text_tag("public domain")),
        ];
        tags.extend_from_slice(tables);
        icc_profile(version, pcs, &tags)
    }

    /// A 256-entry identity byte table.
    fn identity_u8() -> Vec<u8> {
        (0..=255).collect()
    }

    /// A 256-entry identity 16-bit table.
    fn identity_u16() -> Vec<u16> {
        (0..=255).map(|i| i * 257).collect()
    }

    fn curve_set(curves: &[Vec<u8>; 3]) -> Vec<u8> {
        let mut out = Vec::new();
        for curve in curves {
            out.extend_from_slice(curve);
            while out.len() % 4 != 0 {
                out.push(0);
            }
        }
        out
    }

    /// A `lut8` (`mft1`) tag.
    fn lut8_tag(
        grid: u8,
        matrix: [[f32; 3]; 3],
        input: &[Vec<u8>; 3],
        clut: &[u8],
        output: &[Vec<u8>; 3],
    ) -> Vec<u8> {
        let mut out = b"mft1\0\0\0\0".to_vec();
        out.extend_from_slice(&[3, 3, grid, 0]);
        for row in matrix {
            for value in row {
                out.extend_from_slice(&s15(value));
            }
        }
        for table in input {
            out.extend_from_slice(table);
        }
        out.extend_from_slice(clut);
        for table in output {
            out.extend_from_slice(table);
        }
        out
    }

    /// A `lut16` (`mft2`) tag.
    fn lut16_tag(
        grid: u8,
        matrix: [[f32; 3]; 3],
        input: &[Vec<u16>; 3],
        clut: &[u16],
        output: &[Vec<u16>; 3],
    ) -> Vec<u8> {
        let mut out = b"mft2\0\0\0\0".to_vec();
        out.extend_from_slice(&[3, 3, grid, 0]);
        for row in matrix {
            for value in row {
                out.extend_from_slice(&s15(value));
            }
        }
        out.extend_from_slice(&(input[0].len() as u16).to_be_bytes());
        out.extend_from_slice(&(output[0].len() as u16).to_be_bytes());
        for table in input {
            for value in table {
                out.extend_from_slice(&value.to_be_bytes());
            }
        }
        for value in clut {
            out.extend_from_slice(&value.to_be_bytes());
        }
        for table in output {
            for value in table {
                out.extend_from_slice(&value.to_be_bytes());
            }
        }
        out
    }

    /// A `lutAtoB` (`mAB `) tag.
    fn mab_tag(
        grid: [u8; 3],
        a: Option<&[Vec<u8>; 3]>,
        clut: Option<(u8, &[u8])>,
        m: Option<&[Vec<u8>; 3]>,
        matrix: Option<([[f32; 3]; 3], [f32; 3])>,
        b: Option<&[Vec<u8>; 3]>,
    ) -> Vec<u8> {
        let mut out = b"mAB \0\0\0\0".to_vec();
        out.extend_from_slice(&[3, 3, 0, 0]);
        out.extend_from_slice(&[0u8; 20]);
        let mut offsets = [0u32; 5]; // B, matrix, M, CLUT, A
        if let Some(a) = a {
            offsets[4] = out.len() as u32;
            out.extend_from_slice(&curve_set(a));
        }
        if let Some((precision, values)) = clut {
            offsets[3] = out.len() as u32;
            out.extend_from_slice(&grid);
            out.extend_from_slice(&[0u8; 13]);
            out.push(precision);
            out.extend_from_slice(&[0u8; 3]);
            out.extend_from_slice(values);
            while out.len() % 4 != 0 {
                out.push(0);
            }
        }
        if let Some(m) = m {
            offsets[2] = out.len() as u32;
            out.extend_from_slice(&curve_set(m));
        }
        if let Some((matrix, offset)) = matrix {
            offsets[1] = out.len() as u32;
            for row in matrix {
                for value in row {
                    out.extend_from_slice(&s15(value));
                }
            }
            for value in offset {
                out.extend_from_slice(&s15(value));
            }
        }
        if let Some(b) = b {
            offsets[0] = out.len() as u32;
            out.extend_from_slice(&curve_set(b));
        }
        for (i, offset) in offsets.iter().enumerate() {
            out[12 + 4 * i..16 + 4 * i].copy_from_slice(&offset.to_be_bytes());
        }
        out
    }

    /// A `para` type 0 (pure gamma) curve.
    fn gamma_para(gamma: f32) -> Vec<u8> {
        let mut out = b"para\0\0\0\0\0\0\0\0".to_vec();
        out.extend_from_slice(&s15(gamma));
        out
    }

    /// A non-linear RGB to Lab CLUT, sampled on `grid` points per axis, for a v4 Lab PCS.
    fn lab_clut(grid: usize) -> Vec<u8> {
        let mut values = Vec::new();
        for i in 0..grid {
            for j in 0..grid {
                for k in 0..grid {
                    let r = i as f32 / (grid - 1) as f32;
                    let g = j as f32 / (grid - 1) as f32;
                    let b = k as f32 / (grid - 1) as f32;
                    // Cross terms make tetrahedral and trilinear interpolation differ.
                    let l = 0.25 + 0.5 * r + 0.15 * g + 0.05 * b + 0.05 * r * g;
                    let a = 0.5 + 0.25 * (r - g) + 0.1 * (g - b) + 0.05 * r * b;
                    let bb = 0.5 + 0.2 * (b - r) + 0.1 * (r - g) + 0.05 * g * b;
                    for value in [l, a, bb] {
                        values.push((value.clamp(0.0, 1.0) * 255.0).round() as u8);
                    }
                }
            }
        }
        values
    }

    /// The same CLUT at 16-bit precision.
    fn lab_clut_u16(grid: usize) -> Vec<u16> {
        lab_clut(grid)
            .into_iter()
            .map(|value| u16::from(value) * 257)
            .collect()
    }

    /// XYZ (D50) to the normalized PCS XYZ encoding.
    fn encode_xyz(xyz: [f32; 3]) -> [f32; 3] {
        [
            xyz[0] / MAX_ENCODEABLE_XYZ,
            xyz[1] / MAX_ENCODEABLE_XYZ,
            xyz[2] / MAX_ENCODEABLE_XYZ,
        ]
    }

    /// The sRGB to XYZ (D50) matrix as eight CLUT corners, for `lut8` tests.
    fn srgb_clut_u8() -> Vec<u8> {
        let mut clut = Vec::with_capacity(8 * 3);
        for i in 0..2 {
            for j in 0..2 {
                for k in 0..2 {
                    let xyz = mul(
                        [
                            [0.436_075, 0.385_065, 0.143_080],
                            [0.222_505, 0.716_879, 0.060_617],
                            [0.013_932, 0.097_105, 0.714_173],
                        ],
                        [i as f32, j as f32, k as f32],
                    );
                    for value in encode_xyz(xyz) {
                        clut.push((value * 255.0).round() as u8);
                    }
                }
            }
        }
        clut
    }

    /// The pixels the LUT tests convert, as 16-bit samples.
    const LUT_PIXELS: [[u16; 3]; 8] = [
        [65535, 0, 0],
        [0, 65535, 0],
        [0, 0, 65535],
        [13107, 32896, 52428],
        [40092, 20046, 50115],
        [65535, 65535, 65535],
        [32896, 32896, 32896],
        [2570, 5140, 7710],
    ];

    /// Converts `pixels` through the parsed profile, as 8-bit RGB.
    fn convert(bytes: &[u8], pixels: &[[u16; 3]]) -> Vec<u8> {
        let mut image = image(16, pixels);
        Profile::parse(bytes).unwrap().to_srgb(&mut image);
        image.to_rgb8()
    }

    /// Asserts the conversion of `pixels` against `expected`, within two 8-bit levels.
    fn assert_srgb(bytes: &[u8], pixels: &[[u16; 3]], expected: &[[u8; 3]]) {
        let out = convert(bytes, pixels);
        assert_eq!(out.len(), expected.len() * 3);
        for (i, want) in expected.iter().enumerate() {
            let got = &out[3 * i..3 * i + 3];
            for c in 0..3 {
                assert!(
                    (i32::from(got[c]) - i32::from(want[c])).abs() <= 2,
                    "pixel {i} channel {c}: got {got:?}, want {want:?}"
                );
            }
        }
    }

    #[test]
    fn lut8_profile_converts_to_srgb() {
        let table = identity_u8();
        let bytes = lut_profile(
            (2, 1),
            b"XYZ ",
            &[(
                b"A2B0",
                lut8_tag(
                    2,
                    IDENTITY,
                    &[table.clone(), table.clone(), table],
                    &srgb_clut_u8(),
                    &[identity_u8(), identity_u8(), identity_u8()],
                ),
            )],
        );
        // References from littleCMS 2.19 (`transicc -i<profile> -o*sRGB -t1 -w`).
        let expected = [
            [255, 0, 11],
            [13, 254, 0],
            [0, 18, 255],
            [122, 188, 231],
            [205, 151, 227],
            [255, 255, 255],
            [188, 188, 188],
            [55, 79, 96],
        ];
        assert_srgb(&bytes, &LUT_PIXELS, &expected);
    }

    #[test]
    fn lut16_profile_converts_to_srgb() {
        let input = identity_u16();
        let bytes = lut_profile(
            (2, 1),
            b"Lab ",
            &[(
                b"A2B0",
                lut16_tag(
                    3,
                    IDENTITY,
                    &[input.clone(), input.clone(), input],
                    &lab_clut_u16(3),
                    &[identity_u16(), identity_u16(), identity_u16()],
                ),
            )],
        );
        // References from littleCMS 2.19; it reads a `lut16` Lab tag as the legacy v2 encoding.
        let expected = [
            [255, 132, 235],
            [0, 111, 136],
            [43, 81, 0],
            [80, 123, 63],
            [192, 149, 125],
            [255, 247, 232],
            [157, 146, 143],
            [66, 70, 62],
        ];
        assert_srgb(&bytes, &LUT_PIXELS, &expected);
    }

    #[test]
    fn mab_profile_converts_to_srgb() {
        let a = [gamma_para(2.2), gamma_para(2.2), gamma_para(2.2)];
        let m = [gamma_para(0.9), gamma_para(0.9), gamma_para(0.9)];
        let b = [gamma_para(1.1), gamma_para(1.1), gamma_para(1.1)];
        let bytes = lut_profile(
            (4, 3),
            b"Lab ",
            &[(
                b"A2B0",
                mab_tag(
                    [3, 3, 3],
                    Some(&a),
                    Some((1, &lab_clut(3))),
                    Some(&m),
                    Some((
                        [[0.9, 0.05, 0.05], [0.05, 0.9, 0.05], [0.05, 0.05, 0.9]],
                        [0.01, 0.0, -0.01],
                    )),
                    Some(&b),
                ),
            )],
        );
        // References from littleCMS 2.19, through the A, CLUT, M, matrix and B stages.
        let expected = [
            [255, 135, 220],
            [0, 113, 143],
            [55, 89, 0],
            [58, 93, 54],
            [133, 110, 91],
            [255, 232, 216],
            [103, 102, 105],
            [61, 70, 75],
        ];
        assert_srgb(&bytes, &LUT_PIXELS, &expected);
    }

    #[test]
    fn relative_colorimetric_lut_is_preferred() {
        let clut = srgb_clut_u8();
        let table = |value| vec![value; 256];
        let black = lut8_tag(
            2,
            IDENTITY,
            &[table(0), table(0), table(0)],
            &clut,
            &[identity_u8(), identity_u8(), identity_u8()],
        );
        let white = lut8_tag(
            2,
            IDENTITY,
            &[table(255), table(255), table(255)],
            &clut,
            &[identity_u8(), identity_u8(), identity_u8()],
        );
        let red = [[65535, 0, 0]];
        let bytes = lut_profile(
            (2, 1),
            b"XYZ ",
            &[(b"A2B0", white.clone()), (b"A2B1", black)],
        );
        assert_srgb(&bytes, &red, &[[0, 0, 0]]);

        // A relative-colorimetric tag we cannot read falls back to the perceptual one.
        let mut broken = white.clone();
        broken[..4].copy_from_slice(b"junk");
        let bytes = lut_profile((2, 1), b"XYZ ", &[(b"A2B0", white), (b"A2B1", broken)]);
        assert_srgb(&bytes, &red, &[[255, 255, 255]]);
    }

    #[test]
    fn unusable_lut_falls_back_to_matrix_trc() {
        let mut tag = lut8_tag(
            2,
            IDENTITY,
            &[identity_u8(), identity_u8(), identity_u8()],
            &[],
            &[identity_u8(), identity_u8(), identity_u8()],
        );
        tag[..4].copy_from_slice(b"junk");
        let bytes = profile_with_tags(P3, [0.9642, 1.0, 0.8249], &para3(), &[(b"A2B0", tag)]);
        assert!(matches!(Profile::parse(&bytes), Ok(Profile::MatrixTrc(_))));
    }

    #[test]
    fn lut_profiles_reject_unsupported_inputs() {
        let table = identity_u8();
        let identity = || [identity_u8(), identity_u8(), identity_u8()];

        // A LUT that does not map three channels to three channels.
        let mut tag = lut8_tag(
            2,
            IDENTITY,
            &[table.clone(), table.clone(), table.clone()],
            &srgb_clut_u8(),
            &identity(),
        );
        tag[8] = 4;
        let bytes = lut_profile((2, 1), b"XYZ ", &[(b"A2B0", tag)]);
        assert!(Profile::parse(&bytes).is_err());

        // A profile in another input space is refused before its LUT is read.
        let bytes = lut_profile(
            (2, 1),
            b"XYZ ",
            &[(
                b"A2B0",
                lut8_tag(
                    2,
                    IDENTITY,
                    &[table.clone(), table.clone(), table.clone()],
                    &srgb_clut_u8(),
                    &identity(),
                ),
            )],
        );
        let mut bytes = bytes;
        bytes[16..20].copy_from_slice(b"CMYK");
        assert!(Profile::parse(&bytes).is_err());

        // A truncated 16-bit lookup table.
        let input = identity_u16();
        let mut tag = lut16_tag(
            2,
            IDENTITY,
            &[input.clone(), input.clone(), input],
            &[],
            &[identity_u16(), identity_u16(), identity_u16()],
        );
        tag.truncate(55);
        let bytes = lut_profile((2, 1), b"Lab ", &[(b"A2B0", tag)]);
        assert!(Profile::parse(&bytes).is_err());

        // A CLUT whose grid is too large to allocate.
        let tag = lut8_tag(
            255,
            IDENTITY,
            &[table.clone(), table.clone(), table],
            &[],
            &identity(),
        );
        let bytes = lut_profile((2, 1), b"XYZ ", &[(b"A2B0", tag)]);
        assert!(Profile::parse(&bytes).is_err());

        // An unknown LUT type.
        let mut tag = lut8_tag(
            2,
            IDENTITY,
            &[identity_u8(), identity_u8(), identity_u8()],
            &srgb_clut_u8(),
            &identity(),
        );
        tag[..4].copy_from_slice(b"junk");
        let bytes = lut_profile((2, 1), b"XYZ ", &[(b"A2B0", tag)]);
        assert!(Profile::parse(&bytes).is_err());

        // An `mAB` with no processing element at all.
        let tag = mab_tag([3, 3, 3], None, None, None, None, None);
        let bytes = lut_profile((4, 3), b"Lab ", &[(b"A2B0", tag)]);
        assert!(Profile::parse(&bytes).is_err());
    }

    #[test]
    fn p3_profile_converts_to_srgb() {
        let bytes = profile(P3, [0.964_203, 1.0, 0.824_905], &para3());
        let profile = Profile::parse(&bytes).unwrap();
        // Reference values from ColorSync's own conversion; our run over a real photo agreed
        // with ColorSync to 0.2/255 on average.
        let pixels = [
            [65535, 65535, 65535],
            [32768, 32768, 32768],
            [13107, 32768, 52428],
            [58982, 6554, 19661],
        ];
        let mut out = image(16, &pixels);
        profile.to_srgb(&mut out);
        let expected = [
            [65531, 65535, 65535],
            [32766, 32768, 32772],
            [0, 33301, 54021],
            [64433, 0, 18419],
        ];
        for (i, want) in expected.iter().enumerate() {
            for (c, want) in want.iter().enumerate() {
                let got = i32::from(out.data[i * 4 + c]);
                assert!(
                    (got - want).abs() <= 8,
                    "pixel {i} channel {c}: got {got}, want {want}"
                );
            }
        }
        assert_eq!(out.data[3], 65535);
    }

    #[test]
    fn primaries_match_the_profile_chain() {
        // Display P3 through `nclx` and through an equivalent ICC profile agree.
        let bytes = profile(P3, [0.964_203, 1.0, 0.824_905], &para3());
        let profile = Profile::parse(&bytes).unwrap();
        let pixels = [[13107u16, 32768, 52428]];
        let (mut from_icc, mut from_nclx) = (image(16, &pixels), image(16, &pixels));
        profile.to_srgb(&mut from_icc);
        from_primaries(&mut from_nclx, 12, 13, None).unwrap();
        for c in 0..3 {
            let (a, b) = (i32::from(from_icc.data[c]), i32::from(from_nclx.data[c]));
            assert!((a - b).abs() <= 800, "channel {c}: {a} vs {b}");
        }
    }

    #[test]
    fn smpte_240m_transfer_round_trips_and_matches_h273() {
        assert_eq!(transfer_curve(1, 7), Some(Curve::Smpte240M));
        let curve = Curve::Smpte240M;
        // H.273 Table 3: encoded break 4 * 0.0228 = 0.0912, linear break 0.0228.
        for x in [0.0f32, 0.091_2, 1.0] {
            let back = curve.invert(curve.apply(x));
            // At the break point the rounded constants leave a gap of about 6e-5.
            assert!((back - x).abs() < 1e-4, "round trip at {x}: {back}");
        }
        // Encoded to linear, by the H.273 formula computed in f64.
        // 0.0912 itself is left out: the rounded H.273 constants make the two branches differ
        // there by about 1.5e-5, and this implementation takes the power branch at that point.
        for x in [0.02f64, 0.25, 0.5, 0.75] {
            let expected = if x < 0.091_2 {
                x / 4.0
            } else {
                ((x + 0.111_5) / 1.111_5).powf(1.0 / 0.45)
            };
            let got = f64::from(curve.apply(x as f32));
            assert!(
                (got - expected).abs() < 1e-5,
                "decode {x}: {got} vs {expected}"
            );
        }
        // Linear to encoded, by the H.273 formula computed in f64.
        for y in [0.005f64, 0.022_8, 0.1, 0.5, 0.9] {
            let expected = if y < 0.022_8 {
                4.0 * y
            } else {
                1.111_5 * y.powf(0.45) - 0.111_5
            };
            let got = f64::from(curve.invert(y as f32));
            assert!(
                (got - expected).abs() < 1e-5,
                "encode {y}: {got} vs {expected}"
            );
        }
        // An image tagged with transfer 7 is converted instead of refused.
        let pixels = [[13107u16, 32768, 52428], [58982, 6554, 19661]];
        let mut img = image(16, &pixels);
        from_primaries(&mut img, 1, 7, None).unwrap();
    }

    #[test]
    fn bt470m_generic_film_and_h273_22_primaries_convert_to_srgb() {
        // Linear sRGB of white, red, green and blue, computed with colour-science 0.4.7
        // (Bradford adaptation to D65) from the chromaticities in H.273 Table 2:
        // 4 (BT.470 System M), 8 (generic film) and 22 (EBU Tech 3213-E). Linear values are
        // compared so that out-of-gamut channels are not hidden by the clamp to [0, 1].
        let cases: [(u16, [[f32; 3]; 4]); 3] = [
            (
                4,
                [
                    [0.999_84, 1.000_10, 1.000_07],
                    [1.485_99, -0.024_94, -0.027_19],
                    [-0.403_51, 0.953_98, -0.044_10],
                    [-0.082_64, 0.071_06, 1.071_36],
                ],
            ),
            (
                8,
                [
                    [0.999_84, 1.000_10, 1.000_07],
                    [1.346_02, -0.047_21, -0.021_63],
                    [-0.339_15, 1.066_01, -0.061_31],
                    [-0.007_03, -0.018_70, 1.083_02],
                ],
            ),
            (
                22,
                [
                    [0.999_84, 1.000_10, 1.000_07],
                    [1.025_14, 0.019_50, -0.001_74],
                    [-0.026_54, 0.948_02, -0.001_43],
                    [0.001_25, 0.032_58, 1.003_25],
                ],
            ),
        ];
        let inputs = [
            [1.0, 1.0, 1.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
        ];
        for (primaries, expected) in cases {
            let matrix = primaries_matrix(primaries, TargetColorSpace::Srgb)
                .unwrap_or_else(|| panic!("colour primaries {primaries}"));
            for (i, input) in inputs.iter().enumerate() {
                let got = mul(matrix, *input);
                for c in 0..3 {
                    assert!(
                        (got[c] - expected[i][c]).abs() < 1e-3,
                        "primaries {primaries} pixel {i} channel {c}: {got:?} vs {:?}",
                        expected[i]
                    );
                }
            }
            // An image tagged with these primaries is converted instead of refused.
            let mut img = image(16, &[[65535, 65535, 65535], [13107, 32768, 52428]]);
            from_primaries(&mut img, primaries, 13, None).unwrap();
        }
    }

    #[test]
    fn smpte_240m_primaries_match_smpte_170m() {
        // H.273 Table 2 gives primaries 7 (SMPTE ST 240) the same chromaticities as 6.
        for target in [
            TargetColorSpace::Srgb,
            TargetColorSpace::DisplayP3,
            TargetColorSpace::Rec2020,
            TargetColorSpace::AdobeRgb,
        ] {
            let six = primaries_matrix(6, target).unwrap();
            assert_eq!(primaries_matrix(7, target), Some(six), "{target:?}");
        }
        let pixels = [[13107u16, 32768, 52428], [58982, 6554, 19661]];
        let (mut six, mut seven) = (image(16, &pixels), image(16, &pixels));
        from_primaries(&mut six, 6, 13, None).unwrap();
        from_primaries(&mut seven, 7, 13, None).unwrap();
        assert_eq!(seven.data, six.data);
    }

    #[test]
    fn smpte_428_transfer_round_trips_and_matches_h273() {
        assert_eq!(transfer_curve(1, 17), Some(Curve::Smpte428));
        let curve = Curve::Smpte428;
        // H.273 Table 3, code 17: V = (48 * L / 52.37)^(1/2.6), L = (52.37 / 48) * V^2.6.
        for x in [0.0f32, 0.05, 0.25, 0.5, 0.75, 0.967_07, 1.0] {
            let back = curve.invert(curve.apply(x));
            assert!((back - x).abs() < 1e-5, "round trip at {x}: {back}");
            let expected_l = (52.37 / 48.0) * f64::from(x).powf(2.6);
            assert!(
                (f64::from(curve.apply(x)) - expected_l).abs() < 1e-5,
                "decode {x}: {} vs {expected_l}",
                curve.apply(x)
            );
        }
        // Linear values above 1.0 (such as D65 Z = 1.089058) must not be clamped before encoding.
        for l in [0.0f64, 0.2, 0.5, 0.950_456, 1.0, 1.089_058, 52.37 / 48.0] {
            let expected_v = (48.0 * l / 52.37).powf(1.0 / 2.6);
            let got = f64::from(curve.invert(l as f32));
            assert!(
                (got - expected_v).abs() < 1e-5,
                "encode {l}: {got} vs {expected_v}"
            );
        }
    }

    #[test]
    fn smpte_428_xyz_primaries_convert_to_srgb() {
        // Expected values derived from IEC 61966-2-1 sRGB <-> CIE 1931 XYZ (D65) and ITU-T H.273
        // Table 3 transfer 17: V = (48 * XYZ / 52.37)^(1/2.6). Cross-checked with
        // `ffmpeg -f rawvideo -pix_fmt xyz12le -s 1x1 ... -pix_fmt rgb24` (note: ffmpeg's swscale
        // xyz12le path scales D65 white to ~246 due to its own DCI scaling, preserving exact hue).
        for target in [
            TargetColorSpace::Srgb,
            TargetColorSpace::DisplayP3,
            TargetColorSpace::Rec2020,
            TargetColorSpace::AdobeRgb,
        ] {
            assert_eq!(primaries_matrix(10, target), Some(target.xyz_to_rgb()));
        }

        let curve = Curve::Smpte428;
        let encode_xyz = |xyz: [f32; 3]| xyz.map(|v| (curve.invert(v) * 65535.0).round() as u16);

        let cases: [([f32; 3], [u16; 3]); 5] = [
            // D65 white in CIE XYZ -> sRGB white.
            ([0.950_456, 1.0, 1.089_058], [65535, 65535, 65535]),
            // Pure sRGB red, green, blue (CIE 1931 XYZ).
            ([0.412_456, 0.212_673, 0.019_334], [65535, 0, 0]),
            ([0.357_576, 0.715_152, 0.119_192], [0, 65535, 0]),
            ([0.180_437, 0.072_175, 0.950_304], [0, 0, 65535]),
            // Linear sRGB (0.5, 0.25, 0.75) -> sRGB encoded (0.73536, 0.53710, 0.88083).
            ([0.430_945, 0.339_256, 0.752_193], [48192, 35199, 57725]),
        ];
        for (xyz, expected) in cases {
            let mut img = image(16, &[encode_xyz(xyz)]);
            from_primaries(&mut img, 10, 17, None).unwrap();
            for c in 0..3 {
                let diff = i32::from(img.data[c]).abs_diff(i32::from(expected[c]));
                assert!(
                    diff <= 40,
                    "XYZ {xyz:?} ch {c}: got {} vs expected {} (diff {diff})",
                    img.data[c],
                    expected[c]
                );
            }
        }
        // 8-bit D65 white maps to exact [255, 255, 255].
        let enc8 = D65.map(|v| (curve.invert(v) * 255.0).round() as u16);
        let mut img8 = image(8, &[enc8]);
        from_primaries(&mut img8, 10, 17, None).unwrap();
        assert_eq!(&img8.data[..3], &[255, 255, 255]);
    }

    #[test]
    fn in_place_conversion_matches_the_copying_one() {
        // Samples from the conversion that built a new image, before it ran in place.
        let bytes = profile(P3, [0.964_203, 1.0, 0.824_905], &para3());
        let mut icc = image(16, &[[13107, 32768, 52428], [58982, 6554, 19661]]);
        icc.data[3] = 1234;
        let mut nclx = icc.clone();
        Profile::parse(&bytes).unwrap().to_srgb(&mut icc);
        from_primaries(&mut nclx, 12, 13, None).unwrap();
        assert_eq!(icc.data, [0, 33301, 54020, 1234, 64432, 0, 18418, 65535]);
        assert_eq!(nclx.data, [0, 33302, 54021, 1234, 64432, 0, 18419, 65535]);
    }

    #[test]
    fn gamma_curves_are_read_from_curv_and_para() {
        // `curv` with a single value is a pure gamma, as in Adobe RGB profiles.
        let mut gamma = b"curv\0\0\0\0\0\0\0\x01".to_vec();
        gamma.extend_from_slice(&563u16.to_be_bytes()); // 563 / 256 ≈ 2.199
        match parse_curve(&gamma) {
            Some(curve) => assert!((curve.apply(0.5) - 0.5f32.powf(2.199)).abs() < 1e-4),
            None => panic!("a gamma curve was not read"),
        }
        // `curv` with no value is linear.
        assert_eq!(parse_curve(b"curv\0\0\0\0\0\0\0\0"), Some(Curve::Identity));
        // `para` function 0 stores a single gamma, as in DCI-P3 profiles.
        let mut para = b"para\0\0\0\0\0\0\0\0".to_vec();
        para.extend_from_slice(&((2.2f32 * 65536.0) as i32).to_be_bytes());
        match parse_curve(&para) {
            Some(curve) => assert!((curve.apply(0.5) - 0.5f32.powf(2.2)).abs() < 1e-4),
            None => panic!("a parametric gamma curve was not read"),
        }
    }

    #[test]
    fn grey_profiles_keep_greys_neutral() {
        let linear = b"curv\0\0\0\0\0\0\0\0".to_vec();
        let mut grey = profile_with_tags(
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            [0.9642, 1.0, 0.8249],
            &linear,
            &[(b"kTRC", linear.clone())],
        );
        grey[16..20].copy_from_slice(b"GRAY");
        let mut input = image(8, &[[128, 128, 128], [0, 0, 0], [255, 255, 255]]);
        Profile::parse(&grey).unwrap().to_srgb(&mut input);
        // A linear 0.5 grey is sRGB 188.
        let samples: Vec<u16> = input
            .data
            .chunks_exact(4)
            .flat_map(|p| p[..3].to_vec())
            .collect();
        assert_eq!(samples, [188, 188, 188, 0, 0, 0, 255, 255, 255]);

        // Without its tone curve, a grey profile is refused.
        let mut no_curve = profile_with_tags(
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            [0.9642, 1.0, 0.8249],
            &linear,
            &[],
        );
        no_curve[16..20].copy_from_slice(b"GRAY");
        assert!(Profile::parse(&no_curve).is_err());
    }

    #[test]
    fn srgb_and_unsupported_inputs() {
        let pixels = [[10u16, 20, 30]];
        let mut input = image(16, &pixels);
        from_primaries(&mut input, 1, 13, None).unwrap();
        assert_eq!(&input.data[..3], &[10, 20, 30]);

        assert!(from_primaries(&mut input, 12, 100, None).is_err()); // reserved transfer
        assert!(from_primaries(&mut input, 42, 13, None).is_err());
        assert_eq!(&input.data[..3], &[10, 20, 30]); // untouched on error
        assert!(Profile::parse(b"not a profile").is_err());
        assert!(Profile::parse(&[]).is_err());
    }

    fn cmyk_profile(version: (u8, u8), pcs: &[u8; 4], tables: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut bytes = lut_profile(version, pcs, tables);
        bytes[16..20].copy_from_slice(b"CMYK");
        bytes
    }

    fn cmyk_lut8_tag(grid: u8, clut: &[u8]) -> Vec<u8> {
        let mut out = b"mft1\0\0\0\0".to_vec();
        out.extend_from_slice(&[4, 3, grid, 0]);
        for row in IDENTITY {
            for value in row {
                out.extend_from_slice(&s15(value));
            }
        }
        for _ in 0..4 {
            out.extend_from_slice(&identity_u8());
        }
        out.extend_from_slice(clut);
        for _ in 0..3 {
            out.extend_from_slice(&identity_u8());
        }
        out
    }

    fn cmyk_lut16_tag(grid: u8, clut: &[u16]) -> Vec<u8> {
        let mut bytes = b"mft2\0\0\0\0".to_vec();
        bytes.extend_from_slice(&[4, 3, grid, 0]);
        for row in IDENTITY {
            for value in row {
                bytes.extend_from_slice(&s15(value));
            }
        }
        let id = identity_u16();
        bytes.extend_from_slice(&(id.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&(id.len() as u16).to_be_bytes());
        for _ in 0..4 {
            for v in &id {
                bytes.extend_from_slice(&v.to_be_bytes());
            }
        }
        for v in clut {
            bytes.extend_from_slice(&v.to_be_bytes());
        }
        for _ in 0..3 {
            for v in &id {
                bytes.extend_from_slice(&v.to_be_bytes());
            }
        }
        bytes
    }

    fn cmyk_clut_xyz_u8() -> Vec<u8> {
        // Simple subtractive CMYK -> linear RGB = (1 - C)*(1 - K), etc. -> D50 XYZ.
        let mut clut = Vec::with_capacity(16 * 3);
        for c in 0..2 {
            for m in 0..2 {
                for y in 0..2 {
                    for k in 0..2 {
                        let r = (1 - c) as f32 * (1 - k) as f32;
                        let g = (1 - m) as f32 * (1 - k) as f32;
                        let b = (1 - y) as f32 * (1 - k) as f32;
                        let xyz = mul(
                            [
                                [0.436_075, 0.385_065, 0.143_080],
                                [0.222_505, 0.716_879, 0.060_617],
                                [0.013_932, 0.097_105, 0.714_173],
                            ],
                            [r, g, b],
                        );
                        for v in encode_xyz(xyz) {
                            clut.push((v * 255.0).round() as u8);
                        }
                    }
                }
            }
        }
        clut
    }

    #[test]
    fn cmyk_lut8_lut16_and_mab_convert_to_srgb() {
        // lut8 with XYZ PCS
        let tag8 = cmyk_lut8_tag(2, &cmyk_clut_xyz_u8());
        let p8 = cmyk_profile((2, 1), b"XYZ ", &[(b"A2B1", tag8)]);
        let prof8 = Profile::parse(&p8).unwrap();
        let mut img: Image<u8> = Image::new(
            5,
            1,
            8,
            true,
            vec![
                0, 0, 0, 0, // white
                0, 0, 0, 255, // black
                255, 0, 0, 0, // cyan -> red = 0, green = 255, blue = 255
                0, 255, 255, 0, // red ink -> (255, 0, 0)
                0, 0, 0, 128, // 50% K grey
            ],
        );
        prof8.to_srgb(&mut img);
        assert!(!img.has_alpha);
        for (px, want) in [
            (&img.data[0..4], [255, 255, 255, 255]),
            (&img.data[4..8], [0, 0, 0, 255]),
            (&img.data[8..12], [0, 255, 255, 255]),
            (&img.data[12..16], [255, 0, 11, 255]),
            (&img.data[16..20], [187, 187, 187, 255]),
        ] {
            for c in 0..4 {
                assert!(
                    (i32::from(px[c]) - want[c]).abs() <= 4,
                    "cmyk lut8 {px:?} vs {want:?}"
                );
            }
        }

        // lut16 with v2 Lab PCS: constant D50 white (L=100, a=0, b=0 -> v2 [65280, 32768, 32768]).
        let mut lab_v2_clut = Vec::with_capacity(16 * 3);
        for _ in 0..16 {
            lab_v2_clut.extend_from_slice(&[65280u16, 32768, 32768]);
        }
        let tag16 = cmyk_lut16_tag(2, &lab_v2_clut);
        let p16 = cmyk_profile((2, 1), b"Lab ", &[(b"A2B0", tag16)]);
        let mut img16: Image<u8> = Image::new(1, 1, 8, false, vec![64, 128, 32, 10]);
        Profile::parse(&p16).unwrap().to_srgb(&mut img16);
        assert!(img16.data[0] >= 253 && img16.data[1] >= 253 && img16.data[2] >= 253);

        // mAB 4D CLUT (16-bit precision) with Lab PCS.
        let mut mab = b"mAB \0\0\0\0".to_vec();
        mab.extend_from_slice(&[4, 3, 0, 0]);
        mab.extend_from_slice(&[0u8; 20]);
        let clut_off = mab.len() as u32;
        mab[24..28].copy_from_slice(&clut_off.to_be_bytes());
        mab.extend_from_slice(&[2, 2, 2, 2]);
        mab.extend_from_slice(&[0u8; 12]);
        mab.extend_from_slice(&[2, 0, 0, 0]); // precision = 2 (16-bit)
        for c in 0..2 {
            for m in 0..2 {
                for y in 0..2 {
                    for k in 0..2 {
                        let l = ((1 - c) + (1 - m) + (1 - y)) as f32 / 3.0 * (1.0 - 0.8 * k as f32);
                        mab.extend_from_slice(&((l * 65535.0) as u16).to_be_bytes());
                        mab.extend_from_slice(&32896u16.to_be_bytes());
                        mab.extend_from_slice(&32896u16.to_be_bytes());
                    }
                }
            }
        }
        let pmab = cmyk_profile((4, 3), b"Lab ", &[(b"A2B0", mab)]);
        let mut white: Image<u8> = Image::new(1, 1, 8, true, vec![0, 0, 0, 0]);
        Profile::parse(&pmab).unwrap().to_srgb(&mut white);
        assert!(!white.has_alpha);
        assert!(white.data[0] >= 252 && white.data[1] >= 252 && white.data[2] >= 252);
    }

    #[test]
    fn cmyk_rejects_missing_or_oversized_cluts() {
        // CMYK without any A2B tag is rejected.
        let bare = cmyk_profile((4, 3), b"Lab ", &[]);
        assert!(Profile::parse(&bare).is_err());

        // CMYK mft1 with grid == 0 is rejected (4->3 requires a CLUT).
        let zero_grid = cmyk_lut8_tag(0, &[]);
        let p_zero = cmyk_profile((2, 1), b"XYZ ", &[(b"A2B0", zero_grid)]);
        assert!(Profile::parse(&p_zero).is_err());

        // CMYK 4D CLUT exceeding `1 << 23` cap (`60^4 * 3 = 38.8M > 8.38M`).
        let mut huge = cmyk_lut8_tag(60, &[]);
        huge.truncate(2000);
        let p_huge = cmyk_profile((2, 1), b"XYZ ", &[(b"A2B0", huge)]);
        assert!(Profile::parse(&p_huge).is_err());
    }

    #[test]
    fn lab_profiles_convert_to_srgb() {
        // Direct Lab v4 profile (no A2B tag) + Lab mAB LUT profile.
        let mut direct_v4 = lut_profile((4, 3), b"Lab ", &[]);
        direct_v4[16..20].copy_from_slice(b"Lab ");
        let prof_v4 = Profile::parse(&direct_v4).unwrap();
        // L*=100 -> 255, a*=0, b*=0 -> 128; L*=50 -> ~128, a*=0, b*=0 -> 128.
        let mut pixels = image(8, &[[255, 128, 128], [128, 128, 128]]);
        prof_v4.to_srgb(&mut pixels);
        assert!(pixels.data[0] >= 253 && pixels.data[1] >= 253 && pixels.data[2] >= 253);
        let mid = &pixels.data[4..7];
        assert!(
            (i32::from(mid[0]) - 119).abs() <= 4
                && (i32::from(mid[1]) - 119).abs() <= 4
                && (i32::from(mid[2]) - 119).abs() <= 4,
            "mid Lab grey -> sRGB: {mid:?}"
        );

        // Lab v2 direct profile (`L* = 100` is code `65280` out of `65535`).
        let mut direct_v2 = lut_profile((2, 1), b"Lab ", &[]);
        direct_v2[16..20].copy_from_slice(b"Lab ");
        let mut pv2 = image(16, &[[65280, 32768, 32768]]);
        Profile::parse(&direct_v2).unwrap().to_srgb(&mut pv2);
        assert!(pv2.data[0] >= 65400 && pv2.data[1] >= 65400 && pv2.data[2] >= 65400);

        // Lab mft2 LUT profile.
        let mut lut_lab = lut16_tag(
            2,
            IDENTITY,
            &[identity_u16(), identity_u16(), identity_u16()],
            &[65280u16; 8 * 3],
            &[identity_u16(), identity_u16(), identity_u16()],
        );
        let mut prof_lut = lut_profile((2, 1), b"Lab ", &[(b"A2B0", std::mem::take(&mut lut_lab))]);
        prof_lut[16..20].copy_from_slice(b"Lab ");
        assert!(Profile::parse(&prof_lut).is_ok());
    }

    #[test]
    fn q14_fast_path_matches_f32_reference_on_large_image() {
        let matrix = primaries_matrix(12, TargetColorSpace::Srgb).unwrap();
        let curve = transfer_curve(1, 13).unwrap();
        let w = 256u32;
        let h = 260u32; // 66,560 pixels -> exercises both Q14 fast path and multithreaded chunks
        let mut data = Vec::with_capacity((w * h * 4) as usize);
        for i in 0..(w * h) {
            data.push(((i * 17) & 255) as u8);
            data.push(((i * 31) & 255) as u8);
            data.push(((i * 73) & 255) as u8);
            data.push(255);
        }
        let mut img = Image::<u8>::new(w, h, 8, false, data.clone());
        super::convert(&mut img, matrix, TargetColorSpace::Srgb, 4, None, |_, x| {
            curve.apply(x)
        })
        .unwrap();

        let encode = TargetEncoder::new(255, TargetColorSpace::Srgb);
        for (fast, orig) in img.data.chunks_exact(4).zip(data.chunks_exact(4)) {
            let linear = [
                curve.apply(f32::from(orig[0]) / 255.0),
                curve.apply(f32::from(orig[1]) / 255.0),
                curve.apply(f32::from(orig[2]) / 255.0),
            ];
            let mixed = mul(matrix, linear);
            for c in 0..3 {
                let ref_v = encode.encode(mixed[c]) as i32;
                let got_v = i32::from(fast[c]);
                assert!(
                    (got_v - ref_v).abs() <= 1,
                    "channel {c} mismatch: got {got_v}, ref {ref_v} for {orig:?}"
                );
            }
            assert_eq!(fast[3], 255);
        }
    }

    #[test]
    fn pq_tone_map_honours_cancel_single_and_multi_thread() {
        let w = 256u32;
        let h = 256u32;
        let data = vec![512u16; (w * h * 4) as usize];
        let control = DecodeControl::new();
        control.cancel();
        for threads in [1usize, 4] {
            let mut img = Image::<u16>::new(w, h, 10, false, data.clone());
            let err = from_primaries_to_controlled(
                &mut img,
                9,
                16,
                None,
                TargetColorSpace::Srgb,
                threads,
                Some(&control),
            )
            .unwrap_err();
            assert!(
                matches!(err, Error::Cancelled),
                "threads={threads} returned {err:?}"
            );
        }
    }
}
