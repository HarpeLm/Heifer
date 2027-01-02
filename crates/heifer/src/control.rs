//! Cancellation and progress reporting for long-running decodes: the types live in `heifer-core`.

pub use heifer_core::{DecodeControl, DecodeProgress};

use crate::Error;

/// The checks heifer's decoders make on a [`DecodeControl`].
pub(crate) trait ControlExt {
    /// `Err(Error::Cancelled)` once [`DecodeControl::cancel`] has been called.
    fn check(&self) -> Result<(), Error>;
    /// Reports `completed` units of work out of `total`.
    #[cfg(any(feature = "_heif", feature = "png"))]
    fn report(&self, completed: usize, total: usize);
}

impl ControlExt for DecodeControl {
    fn check(&self) -> Result<(), Error> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    #[cfg(any(feature = "_heif", feature = "png"))]
    fn report(&self, completed: usize, total: usize) {
        self.report_progress(DecodeProgress::new(completed, total));
    }
}
