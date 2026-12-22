//! WebP encoder: lossy (VP8, RFC 6386) and lossless (VP8L, RFC 9649) images, alpha and animation.

pub mod alpha;
mod animation;
pub mod riff;
mod still;
pub mod vp8;
pub mod vp8l;

pub use animation::AnimationEncoder;
pub use still::{Config, encode};

/// Errors produced while encoding an image.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The input picture is not valid.
    InvalidInput(&'static str),
    /// A valid input this encoder does not handle.
    Unsupported(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported: {msg}"),
        }
    }
}

impl std::error::Error for Error {}

/// Speed and compression trade-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SpeedPreset {
    /// Fastest, larger files.
    Fast,
    /// Balanced (default).
    #[default]
    Medium,
    /// Smallest files.
    Slow,
    /// Between [`Medium`](Self::Medium) and [`Slow`](Self::Slow).
    Thorough,
}
