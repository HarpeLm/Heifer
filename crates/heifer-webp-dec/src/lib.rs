//! WebP decoder: lossy (VP8, RFC 6386) and lossless (VP8L, RFC 9649) images, alpha and animation.

pub mod alpha;
pub mod animation;
pub mod container;
pub mod vp8;
pub mod vp8l;

/// Errors returned while reading a WebP file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The data ended before a complete syntax element could be read.
    UnexpectedEof,
    /// A syntax element has a value forbidden by the specification.
    Invalid(&'static str),
    /// A valid feature this decoder does not handle.
    Unsupported(&'static str),
    /// The image has more pixels than the caller allows.
    TooLarge,
    /// The decode was cancelled through its `DecodeControl`.
    Cancelled,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnexpectedEof => f.write_str("unexpected end of data"),
            Self::Invalid(msg) => write!(f, "invalid WebP: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported WebP feature: {msg}"),
            Self::TooLarge => f.write_str("the image has too many pixels"),
            Self::Cancelled => f.write_str("decoding cancelled"),
        }
    }
}

impl std::error::Error for Error {}
