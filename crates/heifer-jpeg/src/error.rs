use std::fmt;

/// Why a JPEG file could not be decoded or encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The data are not a JPEG file.
    NotJpeg,
    /// The file ends too early.
    UnexpectedEof,
    /// The file is damaged or breaks the rules of the format.
    Corrupt(&'static str),
    /// The file uses a part of the format that is not implemented, such as arithmetic coding.
    Unsupported(&'static str),
    /// The samples do not have 8 bits, but this number.
    UnsupportedPrecision(u8),
    /// The image, or the memory or the work it needs, is larger than [`Options`](crate::Options)
    /// allow.
    Limits,
    /// What was given to the encoder is not a JPEG image: its size, its depth or its metadata.
    InvalidInput(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotJpeg => f.write_str("not a JPEG file"),
            Self::UnexpectedEof => f.write_str("the JPEG file ends too early"),
            Self::Corrupt(what) => write!(f, "damaged JPEG file: {what}"),
            Self::Unsupported(what) => write!(f, "unsupported JPEG file: {what}"),
            Self::UnsupportedPrecision(bits) => {
                write!(f, "unsupported JPEG file: samples of {bits} bits")
            }
            Self::Limits => f.write_str("the JPEG image exceeds the limits"),
            Self::InvalidInput(what) => write!(f, "cannot be written as JPEG: {what}"),
        }
    }
}

impl std::error::Error for Error {}
