//! Errors returned when a TIFF file is malformed, uses an unsupported feature or cannot be
//! encoded.

use core::fmt;

/// Why a TIFF file could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The file ends before a structure it announces.
    UnexpectedEof,
    /// The byte-order mark, the magic number or the first IFD offset is invalid.
    InvalidHeader,
    /// A BigTIFF header with an unsupported version or offset size.
    UnsupportedBigTiff,
    /// An IFD is outside the file, truncated, or has an impossible entry count.
    InvalidIfd,
    /// A required tag is missing.
    MissingTag(&'static str),
    /// A tag has the wrong type, count or value.
    InvalidTag(&'static str),
    /// The compression scheme is not implemented.
    UnsupportedCompression(u16),
    /// The photometric interpretation is not implemented.
    UnsupportedPhotometric(u16),
    /// Only integers of 1 to 16, 24, 32 and 64 bits, and floating-point samples of 16, 32 and 64
    /// bits are supported.
    UnsupportedBitsPerSample(u16),
    /// The photometric interpretation or the compression needs another number of samples.
    UnsupportedSamplesPerPixel(u16),
    /// Only chunky (1) and planar (2) configurations are supported.
    UnsupportedPlanarConfiguration(u16),
    /// Only fill order 1 (most significant bit first) and 2 (least significant bit first) are
    /// supported.
    UnsupportedFillOrder(u16),
    /// Only predictors 1 (none), 2 (horizontal differencing) and 3 (floating point) are supported.
    UnsupportedPredictor(u16),
    /// Complex samples are not supported, nor signed ones that are not gray or RGB.
    UnsupportedSampleFormat(u16),
    /// YCbCr subsampling other than 1, 2 or 4 in each direction, or in separate planes.
    UnsupportedSubSampling(u16, u16),
    /// The image needs more pixels or memory than the configured limits allow.
    Limits,
    /// A compressed strip or tile could not be decoded.
    Decompression,
    /// The pixel data is inconsistent with the tags that describe it.
    Corrupt(&'static str),
    /// A region is empty or not inside its page.
    InvalidRegion,
    /// The reader or the writer failed.
    Io(std::io::ErrorKind),
    /// The image passed to the encoder is invalid or uses an unsupported pixel format.
    InvalidImage(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEof => f.write_str("unexpected end of file"),
            Self::InvalidHeader => f.write_str("invalid TIFF header"),
            Self::UnsupportedBigTiff => f.write_str("unsupported BigTIFF version or offset size"),
            Self::InvalidIfd => f.write_str("invalid IFD"),
            Self::MissingTag(tag) => write!(f, "missing tag {tag}"),
            Self::InvalidTag(tag) => write!(f, "invalid tag {tag}"),
            Self::UnsupportedCompression(value) => {
                write!(f, "unsupported compression {value}")
            }
            Self::UnsupportedPhotometric(value) => {
                write!(f, "unsupported photometric interpretation {value}")
            }
            Self::UnsupportedBitsPerSample(value) => {
                write!(f, "unsupported bits per sample {value}")
            }
            Self::UnsupportedSamplesPerPixel(value) => {
                write!(f, "unsupported samples per pixel {value}")
            }
            Self::UnsupportedPlanarConfiguration(value) => {
                write!(f, "unsupported planar configuration {value}")
            }
            Self::UnsupportedFillOrder(value) => {
                write!(f, "unsupported fill order {value}")
            }
            Self::UnsupportedPredictor(value) => {
                write!(f, "unsupported predictor {value}")
            }
            Self::UnsupportedSampleFormat(value) => {
                write!(f, "unsupported sample format {value}")
            }
            Self::UnsupportedSubSampling(horizontal, vertical) => {
                write!(f, "unsupported YCbCr subsampling {horizontal}x{vertical}")
            }
            Self::Limits => f.write_str("image exceeds the configured limits"),
            Self::Decompression => f.write_str("could not decompress a strip or tile"),
            Self::Corrupt(reason) => write!(f, "corrupt TIFF: {reason}"),
            Self::InvalidRegion => f.write_str("the region is empty or outside the page"),
            Self::Io(kind) => write!(f, "could not read or write the file: {kind}"),
            Self::InvalidImage(reason) => write!(f, "invalid image for TIFF: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// Not a public conversion, which would make `heifer-jpeg` a part of the API.
    pub(crate) fn from_jpeg(error: heifer_jpeg::Error) -> Self {
        match error {
            heifer_jpeg::Error::Unsupported(_) => Self::UnsupportedCompression(7),
            heifer_jpeg::Error::UnsupportedPrecision(bits) => {
                Self::UnsupportedBitsPerSample(bits.into())
            }
            heifer_jpeg::Error::Limits => Self::Limits,
            _ => Self::Decompression,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.kind())
    }
}
