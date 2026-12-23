//! HEVC (H.265) intra-only encoder for HEIF still images.
//!
//! Spec: ITU-T H.265. Only intra coding is needed for still images. The encoder produces
//! Main, Main 10 and Format Range Extensions (4:4:4) streams, with 4:2:0, 4:4:4 or monochrome
//! planes, lossy or lossless, that the `heifer-hevc-dec` decoder reconstructs exactly as the
//! encoder predicted them.
//!
//! ```
//! use heifer_hevc_enc::encoder::{EncoderConfig, Planes, encode_picture};
//!
//! let (w, h) = (64, 48);
//! let y = vec![128u8; w * h];
//! let chroma = vec![128u8; (w / 2) * (h / 2)];
//! let planes = Planes { y: &y, chroma: Some((&chroma, &chroma)) };
//! let picture = encode_picture(w as u32, h as u32, planes, &EncoderConfig::default()).unwrap();
//! let frame = heifer_hevc_dec::decoder::decode_picture(&picture.annex_b(), Default::default())
//!     .unwrap();
//! assert_eq!(frame.planes[0][0], 128);
//! ```

// `encoder` is the stable API. `cabac` is internal (used by the fuzz targets) and hidden from
// the documentation.
#[doc(hidden)]
pub mod cabac;
pub mod encoder;
mod estimate;
mod fast;
mod params;
mod rdo;
mod sao;
mod transform;

/// Errors produced while encoding an image.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The input picture is not valid.
    InvalidInput(&'static str),
    /// The parameter sets written could not be read back (a bug).
    Internal(heifer_hevc_dec::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::Internal(err) => write!(f, "internal error: {err}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidInput(_) => None,
            Self::Internal(err) => Some(err),
        }
    }
}

impl From<heifer_hevc_dec::Error> for Error {
    fn from(err: heifer_hevc_dec::Error) -> Self {
        Self::Internal(err)
    }
}
