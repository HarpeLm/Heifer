//! TIFF tag numbers and the enums exposed in [`ImageInfo`](crate::ImageInfo).

/// Tag numbers (TIFF 6.0, its technical notes and the ICC specification).
pub(crate) mod tag {
    pub const IMAGE_WIDTH: u16 = 256;
    pub const IMAGE_LENGTH: u16 = 257;
    pub const BITS_PER_SAMPLE: u16 = 258;
    pub const COMPRESSION: u16 = 259;
    pub const PHOTOMETRIC_INTERPRETATION: u16 = 262;
    pub const FILL_ORDER: u16 = 266;
    pub const IMAGE_DESCRIPTION: u16 = 270;
    pub const MAKE: u16 = 271;
    pub const MODEL: u16 = 272;
    pub const STRIP_OFFSETS: u16 = 273;
    pub const ORIENTATION: u16 = 274;
    pub const SAMPLES_PER_PIXEL: u16 = 277;
    pub const ROWS_PER_STRIP: u16 = 278;
    pub const STRIP_BYTE_COUNTS: u16 = 279;
    pub const X_RESOLUTION: u16 = 282;
    pub const Y_RESOLUTION: u16 = 283;
    pub const PLANAR_CONFIGURATION: u16 = 284;
    pub const T4_OPTIONS: u16 = 292;
    pub const RESOLUTION_UNIT: u16 = 296;
    pub const SOFTWARE: u16 = 305;
    pub const DATE_TIME: u16 = 306;
    pub const ARTIST: u16 = 315;
    pub const PREDICTOR: u16 = 317;
    pub const COLOR_MAP: u16 = 320;
    pub const TILE_WIDTH: u16 = 322;
    pub const TILE_LENGTH: u16 = 323;
    pub const TILE_OFFSETS: u16 = 324;
    pub const TILE_BYTE_COUNTS: u16 = 325;
    pub const EXTRA_SAMPLES: u16 = 338;
    pub const SAMPLE_FORMAT: u16 = 339;
    pub const JPEG_TABLES: u16 = 347;
    pub const JPEG_PROC: u16 = 512;
    pub const JPEG_INTERCHANGE_FORMAT: u16 = 513;
    pub const JPEG_INTERCHANGE_FORMAT_LENGTH: u16 = 514;
    pub const JPEG_RESTART_INTERVAL: u16 = 515;
    pub const JPEG_Q_TABLES: u16 = 519;
    pub const JPEG_DC_TABLES: u16 = 520;
    pub const JPEG_AC_TABLES: u16 = 521;
    pub const YCBCR_COEFFICIENTS: u16 = 529;
    pub const YCBCR_SUBSAMPLING: u16 = 530;
    pub const REFERENCE_BLACK_WHITE: u16 = 532;
    pub const XMP: u16 = 700;
    pub const COPYRIGHT: u16 = 33432;
    pub const EXIF_IFD: u16 = 34665;
    pub const ICC_PROFILE: u16 = 34675;
    pub const GPS_IFD: u16 = 34853;
    pub const INTEROPERABILITY_IFD: u16 = 40965;
}

/// How the samples of a TIFF image are compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Compression {
    /// Compression 1: samples are stored as they are.
    None,
    /// Compression 2: CCITT modified Huffman run lengths, for bilevel images. Read only.
    CcittRle,
    /// Compression 3: CCITT T.4 (Group 3 fax), for bilevel images. Read only.
    Group3,
    /// Compression 4: CCITT T.6 (Group 4 fax), for bilevel images. Read only.
    Group4,
    /// Compression 6: JPEG as TIFF 6.0 first described it. Read only.
    OldJpeg,
    /// Compression 7: JPEG. Read only.
    Jpeg,
    /// Compression 5: TIFF LZW.
    Lzw,
    /// Compression 8 or 32946: Deflate (zlib).
    Deflate,
    /// Compression 32773: PackBits run-length encoding.
    PackBits,
    /// Compression 34925: LZMA2. Read only.
    Lzma,
    /// Compression 50000: Zstandard. Read only.
    Zstd,
    /// Compression 50001: WebP. Read only.
    WebP,
    /// A compression scheme this decoder does not implement.
    Other(u16),
}

impl Compression {
    pub(crate) fn from_u16(value: u16) -> Self {
        match value {
            1 => Self::None,
            2 => Self::CcittRle,
            3 => Self::Group3,
            4 => Self::Group4,
            6 => Self::OldJpeg,
            7 => Self::Jpeg,
            5 => Self::Lzw,
            8 | 32946 => Self::Deflate,
            32773 => Self::PackBits,
            34925 => Self::Lzma,
            50000 => Self::Zstd,
            50001 => Self::WebP,
            other => Self::Other(other),
        }
    }

    /// The compression number written in the TIFF tag.
    pub(crate) fn code(self) -> u16 {
        match self {
            Self::None => 1,
            Self::CcittRle => 2,
            Self::Group3 => 3,
            Self::Group4 => 4,
            Self::OldJpeg => 6,
            Self::Jpeg => 7,
            Self::Lzw => 5,
            Self::Deflate => 8,
            Self::PackBits => 32773,
            Self::Lzma => 34925,
            Self::Zstd => 50000,
            Self::WebP => 50001,
            Self::Other(value) => value,
        }
    }
}

/// How the samples of a TIFF image map to colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Photometric {
    /// 0: grayscale, 0 is white.
    WhiteIsZero,
    /// 1: grayscale, 0 is black.
    BlackIsZero,
    /// 2: red, green and blue samples.
    Rgb,
    /// 3: an index into the `ColorMap` tag.
    Palette,
    /// 4: a transparency mask.
    TransparencyMask,
    /// 5: cyan, magenta, yellow and black samples.
    Cmyk,
    /// 6: luminance and chrominance samples.
    YCbCr,
    /// 8: CIE L\*a\*b\*, with signed a\* and b\*.
    CieLab,
    /// 9: CIE L\*a\*b\* as ICC profiles store it.
    IccLab,
    /// An interpretation this decoder does not implement.
    Other(u16),
}

impl Photometric {
    pub(crate) fn from_u16(value: u16) -> Self {
        match value {
            0 => Self::WhiteIsZero,
            1 => Self::BlackIsZero,
            2 => Self::Rgb,
            3 => Self::Palette,
            4 => Self::TransparencyMask,
            5 => Self::Cmyk,
            6 => Self::YCbCr,
            8 => Self::CieLab,
            9 => Self::IccLab,
            other => Self::Other(other),
        }
    }

    /// The number of colour channels before any extra sample.
    pub(crate) fn colour_channels(self) -> Option<usize> {
        match self {
            Self::WhiteIsZero | Self::BlackIsZero | Self::Palette | Self::TransparencyMask => {
                Some(1)
            }
            Self::Rgb | Self::YCbCr | Self::CieLab | Self::IccLab => Some(3),
            Self::Cmyk => Some(4),
            Self::Other(_) => None,
        }
    }
}

/// The orientation tag, as stored in TIFF (1 to 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Orientation {
    /// 1: row 0 is the top, column 0 is the left.
    TopLeft,
    /// 2: row 0 is the top, column 0 is the right.
    TopRight,
    /// 3: row 0 is the bottom, column 0 is the right.
    BottomRight,
    /// 4: row 0 is the bottom, column 0 is the left.
    BottomLeft,
    /// 5: row 0 is the left, column 0 is the top.
    LeftTop,
    /// 6: row 0 is the right, column 0 is the top.
    RightTop,
    /// 7: row 0 is the right, column 0 is the bottom.
    RightBottom,
    /// 8: row 0 is the left, column 0 is the bottom.
    LeftBottom,
    /// An orientation value outside 1 to 8.
    Other(u16),
}

impl Orientation {
    pub(crate) fn from_u16(value: u16) -> Self {
        match value {
            1 => Self::TopLeft,
            2 => Self::TopRight,
            3 => Self::BottomRight,
            4 => Self::BottomLeft,
            5 => Self::LeftTop,
            6 => Self::RightTop,
            7 => Self::RightBottom,
            8 => Self::LeftBottom,
            other => Self::Other(other),
        }
    }

    /// The value written in the TIFF tag.
    pub(crate) fn code(self) -> u16 {
        match self {
            Self::TopLeft => 1,
            Self::TopRight => 2,
            Self::BottomRight => 3,
            Self::BottomLeft => 4,
            Self::LeftTop => 5,
            Self::RightTop => 6,
            Self::RightBottom => 7,
            Self::LeftBottom => 8,
            Self::Other(value) => value,
        }
    }
}
