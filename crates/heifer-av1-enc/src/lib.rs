//! AV1 intra encoder for AVIF still images.
//!
//! Spec: AV1 Bitstream & Decoding Process Specification (AOMedia). A still picture is one key
//! frame after a reduced still picture header. Blocks are predicted and reconstructed with the
//! code of the `heifer-av1-dec` decoder, so that it, and any conforming decoder, reproduces the
//! encoder's picture exactly.
//!
//! ```
//! use heifer_av1_enc::encoder::{EncoderConfig, Planes, encode_image};
//!
//! let (w, h) = (64, 48);
//! let y = vec![128u16; w * h];
//! let chroma = vec![128u16; (w / 2) * (h / 2)];
//! let planes = Planes { y: &y, chroma: Some((&chroma, &chroma)), bit_depth: 8 };
//! let image = encode_image(w as u32, h as u32, planes, &EncoderConfig::default()).unwrap();
//! let frames = heifer_av1_dec::frames(&image.data, &image.sequence_header).unwrap();
//! let picture = heifer_av1_dec::decode_frame(&frames[0]).unwrap();
//! assert_eq!(picture.planes[0][0], 128);
//! ```

mod bits;
pub mod encoder;
mod filters;
mod headers;
mod inter;
mod progress;
pub use progress::{ProgressHook, Stage, set_progress_hook};
mod symbol;
mod tile;
mod transform;

/// Errors produced while encoding an image.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The input picture is not valid.
    #[error("invalid input: {0}")]
    InvalidInput(&'static str),
    /// A valid input this encoder does not handle yet.
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
}
