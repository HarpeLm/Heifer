//! Cancellation and progress reporting for long-running decodes.

use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Progress snapshot reported during grid or sequence decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodeProgress {
    /// Units of work completed so far (decoded tiles or frames).
    pub completed: usize,
    /// Total units of work expected.
    pub total: usize,
}

impl DecodeProgress {
    /// Creates a progress snapshot.
    pub const fn new(completed: usize, total: usize) -> Self {
        Self { completed, total }
    }
}

type ProgressCallback = AssertUnwindSafe<Arc<dyn Fn(DecodeProgress) + Send + Sync>>;

/// Cancellation handle and optional progress callback for long-running decodes.
///
/// Cloning a `DecodeControl` shares the same cancellation state, so another thread can call
/// [`cancel`](Self::cancel) while a grid or sequence decode is running.
#[derive(Default)]
pub struct DecodeControl {
    cancelled: Arc<AtomicBool>,
    progress: Option<ProgressCallback>,
}

impl Clone for DecodeControl {
    fn clone(&self) -> Self {
        Self {
            cancelled: Arc::clone(&self.cancelled),
            progress: self
                .progress
                .as_ref()
                .map(|cb| AssertUnwindSafe(Arc::clone(&cb.0))),
        }
    }
}

impl DecodeControl {
    /// Creates an active control handle with no progress callback.
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation of any ongoing or subsequent decode using this handle.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Returns `true` if [`cancel`](Self::cancel) has been called.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// The flag that [`cancel`](Self::cancel) sets, for decoders that only take one.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    /// Attaches a progress callback invoked as tiles or frames finish decoding.
    #[must_use]
    pub fn with_progress<F>(mut self, callback: F) -> Self
    where
        F: Fn(DecodeProgress) + Send + Sync + 'static,
    {
        self.progress = Some(AssertUnwindSafe(Arc::new(callback)));
        self
    }

    /// Calls the progress callback, if any, with `progress`. Decoders call it as tiles or frames
    /// finish.
    pub fn report_progress(&self, progress: DecodeProgress) {
        if let Some(cb) = &self.progress {
            (cb.0)(progress);
        }
    }
}

impl fmt::Debug for DecodeControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodeControl")
            .field("cancelled", &self.is_cancelled())
            .field("has_progress", &self.progress.is_some())
            .finish()
    }
}
