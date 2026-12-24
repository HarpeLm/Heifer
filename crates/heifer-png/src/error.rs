use std::fmt;

/// Why a PNG file could not be decoded or encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The data are not a PNG file.
    NotPng,
    /// The file ends too early.
    UnexpectedEof,
    /// The file is damaged or breaks the rules of the format.
    Corrupt(&'static str),
    /// The checksum of a chunk that the pixels need is wrong.
    Checksum([u8; 4]),
    /// The image, or the memory it needs, is larger than [`Options`](crate::Options) allow.
    Limits,
    /// What was given to the encoder is not a PNG image: its size, its depth or its metadata.
    InvalidInput(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPng => f.write_str("not a PNG file"),
            Self::UnexpectedEof => f.write_str("the PNG file ends too early"),
            Self::Corrupt(what) => write!(f, "damaged PNG file: {what}"),
            Self::Checksum(name) => {
                write!(f, "wrong checksum in PNG chunk {}", name.escape_ascii())
            }
            Self::Limits => f.write_str("the PNG image exceeds the limits"),
            Self::InvalidInput(what) => write!(f, "cannot be written as PNG: {what}"),
        }
    }
}

impl std::error::Error for Error {}
