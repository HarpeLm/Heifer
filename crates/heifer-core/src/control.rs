//! Cancellation and progress reporting for long-running decodes.

use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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
/// [`cancel`](Self::cancel) while a grid or sequence decode is running. It can also accept
/// [damaged images](Self::with_damaged_tiles).
#[derive(Default)]
pub struct DecodeControl {
    cancelled: Arc<AtomicBool>,
    progress: Option<ProgressCallback>,
    keep_damaged: bool,
    damaged_tiles: Arc<AtomicUsize>,
}

impl Clone for DecodeControl {
    fn clone(&self) -> Self {
        Self {
            cancelled: Arc::clone(&self.cancelled),
            progress: self
                .progress
                .as_ref()
                .map(|cb| AssertUnwindSafe(Arc::clone(&cb.0))),
            keep_damaged: self.keep_damaged,
            damaged_tiles: Arc::clone(&self.damaged_tiles),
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

    /// Accepts photos that are truncated or damaged in part, as after an interrupted download: the
    /// tiles that do not decode are black, and [`damaged_tiles`](Self::damaged_tiles) counts them.
    /// An alpha plane that does not decode leaves the image opaque there. Without this, or when no
    /// tile decodes, as in images made of a single one, decoding fails. It also fails if the
    /// description of the grid is lost, which the files that heifer writes store after the tiles.
    ///
    /// Damaged data can also decode, to wrong pixels: nothing tells these.
    #[must_use]
    pub fn with_damaged_tiles(mut self) -> Self {
        self.keep_damaged = true;
        self
    }

    /// Whether [`with_damaged_tiles`](Self::with_damaged_tiles) was asked for.
    pub fn accepts_damaged_tiles(&self) -> bool {
        self.keep_damaged
    }

    /// How many tiles were missing or damaged in the images decoded with this handle or its clones,
    /// those of alpha planes included. 0 if the images are complete.
    pub fn damaged_tiles(&self) -> usize {
        self.damaged_tiles.load(Ordering::Acquire)
    }

    /// Adds `count` to [`damaged_tiles`](Self::damaged_tiles). For decoders.
    pub fn report_damaged_tiles(&self, count: usize) {
        self.damaged_tiles.fetch_add(count, Ordering::AcqRel);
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

    /// A control for one part of a decode that this one follows as a whole: it is cancelled with
    /// it, but has no progress callback and counts its own damaged tiles.
    #[must_use]
    pub fn for_part(&self) -> Self {
        Self {
            progress: None,
            damaged_tiles: Arc::default(),
            ..self.clone()
        }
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
            .field("accepts_damaged_tiles", &self.keep_damaged)
            .field("damaged_tiles", &self.damaged_tiles())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn cancel_flag_and_damaged_tiles_are_shared_with_clones() {
        let control = DecodeControl::new();
        assert!(!control.is_cancelled());
        assert!(!control.accepts_damaged_tiles());
        assert_eq!(control.damaged_tiles(), 0);

        let control = control.with_damaged_tiles();
        assert!(control.accepts_damaged_tiles());

        let clone = control.clone();
        clone.report_damaged_tiles(2);
        control.report_damaged_tiles(3);
        assert_eq!(control.damaged_tiles(), 5);
        assert_eq!(clone.damaged_tiles(), 5);

        let flag = control.cancel_flag();
        assert!(!flag.load(Ordering::Acquire));
        clone.cancel();
        assert!(control.is_cancelled());
        assert!(flag.load(Ordering::Acquire));
    }

    #[test]
    fn progress_callback_receives_updates() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&events);
        let control = DecodeControl::new().with_progress(move |p| {
            seen.lock().unwrap().push(p);
        });
        let progress = DecodeProgress {
            completed: 2,
            total: 4,
        };
        control.report_progress(progress);
        assert_eq!(*events.lock().unwrap(), vec![progress]);
        let debug = format!("{control:?}");
        assert!(debug.contains("has_progress: true"));
        assert!(debug.contains("cancelled: false"));
    }

    #[test]
    fn for_part_shares_cancel_and_isolates_progress_and_damaged_tiles() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&events);
        let parent = DecodeControl::new()
            .with_damaged_tiles()
            .with_progress(move |p| {
                seen.lock().unwrap().push(p);
            });
        let part = parent.for_part();
        assert!(part.accepts_damaged_tiles());
        assert!(!part.is_cancelled());

        part.report_progress(DecodeProgress {
            completed: 1,
            total: 1,
        });
        assert!(events.lock().unwrap().is_empty());

        part.report_damaged_tiles(3);
        assert_eq!(part.damaged_tiles(), 3);
        assert_eq!(parent.damaged_tiles(), 0);

        parent.cancel();
        assert!(part.is_cancelled());

        let parent2 = DecodeControl::new();
        let part2 = parent2.for_part();
        part2.cancel();
        assert!(parent2.is_cancelled());
    }
}
