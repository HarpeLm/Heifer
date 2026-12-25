//! What a file says besides its pixels.

/// Metadata of a JPEG file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Metadata {
    /// ICC profile, joined from its `APP2` segments. The decoding functions do not apply it.
    pub icc: Option<Vec<u8>>,
    /// EXIF data (`APP1`), which start with a TIFF header: without the `Exif\0\0` prefix. The
    /// encoder takes them with it too.
    pub exif: Option<Vec<u8>>,
    /// XMP packet (`APP1`), without the extended part.
    pub xmp: Option<Vec<u8>>,
    /// Extended XMP, joined from its `APP1` segments: a second packet, for what does not fit in the
    /// first one.
    pub extended_xmp: Option<Vec<u8>>,
    /// IPTC-IIM records, from the Photoshop resources (`APP13`).
    pub iptc: Option<Vec<u8>>,
    /// Physical size or shape of the pixels (`JFIF`).
    pub density: Option<Density>,
    /// How to turn the image to display it, from 1 to 8, as the EXIF data say. The decoding
    /// functions do not turn the pixels. The encoder ignores it, and writes `exif` as it is.
    pub orientation: Option<u8>,
}

/// Physical size or shape of the pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Density {
    /// Pixels per unit, horizontally.
    pub x: u16,
    /// Pixels per unit, vertically.
    pub y: u16,
    /// The unit.
    pub unit: DensityUnit,
}

/// Unit of a [`Density`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DensityUnit {
    /// Only the shape of the pixels is known.
    Aspect,
    /// Pixels per inch.
    Inch,
    /// Pixels per centimetre.
    Centimetre,
}
