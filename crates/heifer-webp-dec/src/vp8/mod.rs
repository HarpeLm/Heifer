//! Lossy bitstream: VP8 key frames (RFC 6386).

// Internal, shared with the `heifer-webp-enc` encoder so that it predicts and reconstructs exactly
// as this decoder does.
#[doc(hidden)]
pub mod predict;
#[doc(hidden)]
pub mod tables;
#[doc(hidden)]
pub mod transform;
