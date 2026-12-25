//! What a file says besides its pixels.

/// Metadata of a PNG file.
///
/// The encoder takes what the decoder gives, but it refuses values that break the rules of the
/// format, which the decoder does not all check: a profile that is not for the pixels, a matrix
/// other than 0, a keyword with useless spaces, a wrong language tag or an XMP packet with zeros.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Metadata {
    /// ICC profile (`iCCP`).
    pub icc: Option<Vec<u8>>,
    /// Coding-independent code points (`cICP`). They win over every other description of colours.
    pub cicp: Option<Cicp>,
    /// Rendering intent of sRGB pixels (`sRGB`), from 0 to 3.
    pub srgb: Option<u8>,
    /// Gamma of the samples, times 100,000 (`gAMA`): 45,455 for 1/2.2.
    pub gamma: Option<u32>,
    /// Primaries and white point (`cHRM`).
    pub chromaticities: Option<Chromaticities>,
    /// EXIF data (`eXIf`), which start with a TIFF header.
    pub exif: Option<Vec<u8>>,
    /// XMP packet (an `iTXt` chunk of the keyword `XML:com.adobe.xmp`).
    pub xmp: Option<Vec<u8>>,
    /// The other texts (`tEXt`, `zTXt` and `iTXt`).
    pub texts: Vec<Text>,
    /// Physical size of the pixels (`pHYs`).
    pub resolution: Option<Resolution>,
    /// Display on which the image was made (`mDCV`).
    pub mastering_display: Option<MasteringDisplay>,
    /// Light levels of the image (`cLLI`).
    pub content_light: Option<ContentLight>,
}

/// Code points of ITU-T H.273.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cicp {
    /// Colour primaries: 1 for sRGB, 9 for BT.2020, 12 for Display P3.
    pub primaries: u8,
    /// Transfer function: 13 for sRGB, 16 for PQ, 18 for HLG.
    pub transfer: u8,
    /// Matrix coefficients: 0, as PNG samples are RGB ones.
    pub matrix: u8,
    /// Whether the samples use their whole range.
    pub full_range: bool,
}

/// CIE x and y of a white point and of primaries, times 100,000.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chromaticities {
    /// White point.
    pub white: (u32, u32),
    /// Red primary.
    pub red: (u32, u32),
    /// Green primary.
    pub green: (u32, u32),
    /// Blue primary.
    pub blue: (u32, u32),
}

/// A text of the file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Text {
    /// What the text is, such as `Title`, `Author` or `Software`: 1 to 79 Latin-1 characters.
    pub keyword: String,
    /// The text.
    pub text: String,
    /// Language tag, such as `en-GB`; empty if unknown.
    pub language: String,
    /// The keyword in that language; empty if unknown.
    pub translated_keyword: String,
}

/// Physical size of the pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution {
    /// Pixels per unit, horizontally.
    pub x: u32,
    /// Pixels per unit, vertically.
    pub y: u32,
    /// Whether the unit is the metre. Otherwise only the shape of the pixels is known.
    pub per_metre: bool,
}

/// Display on which an image was made (SMPTE ST 2086), in the units of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MasteringDisplay {
    /// CIE x and y of the red, green and blue primaries, times 50,000.
    pub primaries: [(u16, u16); 3],
    /// CIE x and y of the white point, times 50,000.
    pub white: (u16, u16),
    /// Highest luminance, in 0.0001 cd/m².
    pub max_luminance: u32,
    /// Lowest luminance, in 0.0001 cd/m².
    pub min_luminance: u32,
}

/// Light levels (CTA-861.3), in 0.0001 cd/m².
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentLight {
    /// Level of the brightest pixel.
    pub max_content: u32,
    /// Highest average level of a frame.
    pub max_frame_average: u32,
}
