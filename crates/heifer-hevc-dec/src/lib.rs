//! HEVC (H.265) decoder for HEIF still images and image sequences.
//!
//! Spec: ITU-T H.265. Still images use intra coding only; [`sequence`] adds inter prediction
//! (P and B frames) for image sequences.

// The stable API. Everything else is internal: it stays public because `heifer-hevc-enc`,
// `heifer` and the fuzz targets use it, but it is hidden from the documentation and may change
// in any release (see "Stability" in the README).
pub mod decoder;
pub mod sequence;
pub use decoder::{
    DEFAULT_MAX_PIXELS, DecodeOptions, HashCheck, decode_picture, decode_picture_checked,
};
pub use nal::{access_units, split_annex_b};
pub use params::{HrdParameters, SubLayerHrd, TimingInfo};
pub use recon::Frame;
pub use sei::{AlphaChannelInfo, PicStruct, PicTiming, SourceScanType};
pub use sequence::{LayerFrame, SequenceDecoder, SequencePicture};

mod ahead;
#[cfg(test)]
mod ahead_tests;
mod bitreader;
#[doc(hidden)]
pub mod cabac;
#[doc(hidden)]
pub mod contexts;
mod filters;
#[cfg(test)]
mod hostile_tests;
#[doc(hidden)]
pub mod inter;
mod inter16;
#[doc(hidden)]
pub mod nal;
#[cfg(test)]
mod options_tests;
mod pairs;
#[doc(hidden)]
pub mod params;
#[cfg(test)]
mod real_bitstreams_tests;
#[doc(hidden)]
pub mod recon;
mod refs;
#[doc(hidden)]
pub mod scan;
mod sei;
#[cfg(test)]
mod sequence_refs_tests;
#[doc(hidden)]
pub mod slice;
#[doc(hidden)]
pub mod syntax;
#[cfg(test)]
mod testutil;
mod wavefront;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Errors produced while decoding an HEVC bitstream.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The bitstream ended before a complete syntax element could be read.
    UnexpectedEof,
    /// A syntax element has a value forbidden by the specification.
    Invalid(&'static str),
    /// A feature that is not implemented yet.
    Unimplemented(&'static str),
    /// The decoded picture differs from the hash sent in the stream.
    HashMismatch(&'static str),
    /// The flag of [`decoder::DecodeWorkspace::set_cancel`] was raised.
    Cancelled,
}

/// A flag that stops the decoding of a picture, if any: see [`DecodeWorkspace::set_cancel`].
#[derive(Debug, Clone, Default)]
pub(crate) struct Cancel(Option<Arc<AtomicBool>>, Option<Arc<AtomicBool>>);

impl Cancel {
    pub(crate) fn is_raised(&self) -> bool {
        let raised = |flag: &Option<Arc<AtomicBool>>| {
            flag.as_ref().is_some_and(|c| c.load(Ordering::Relaxed))
        };
        raised(&self.0) || raised(&self.1)
    }

    /// Stops when `flag` is raised too.
    pub(crate) fn or(&self, flag: Arc<AtomicBool>) -> Self {
        Self(self.0.clone(), Some(flag))
    }

    pub(crate) fn check(&self) -> Result<(), Error> {
        if self.is_raised() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    pub(crate) fn flag(&self) -> Option<&Arc<AtomicBool>> {
        self.0.as_ref()
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnexpectedEof => f.write_str("unexpected end of bitstream"),
            Self::Invalid(msg) => write!(f, "invalid bitstream: {msg}"),
            Self::Unimplemented(msg) => write!(f, "not implemented: {msg}"),
            Self::HashMismatch(kind) => write!(f, "decoded picture does not match its {kind} hash"),
            Self::Cancelled => f.write_str("decoding cancelled"),
        }
    }
}

impl std::error::Error for Error {}
