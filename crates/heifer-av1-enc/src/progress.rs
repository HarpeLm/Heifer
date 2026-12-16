//! How far one `encode_image` has gone: each stage announces how many steps it has, then counts
//! them, one per 64×64 superblock where the stage works superblock by superblock.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The stages of one picture's encode, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stage {
    /// Partition, mode and transform search, one step per superblock.
    Analysis,
    /// Deblocking filter selection and application, one step.
    Deblock,
    /// CDEF strength search and application, one step per superblock.
    Cdef,
    /// Loop restoration (slow speed only), one step.
    Restoration,
    /// Bitstream writing, one step per superblock.
    Write,
}

/// Called with the stage, the steps done and the stage's steps.
pub type ProgressHook = Box<dyn Fn(Stage, usize, usize) + Send>;

static HAS_HOOK: AtomicBool = AtomicBool::new(false);
static HOOK: Mutex<Option<ProgressHook>> = Mutex::new(None);
static STAGE: Mutex<Stage> = Mutex::new(Stage::Analysis);
static DONE: AtomicUsize = AtomicUsize::new(0);
static TOTAL: AtomicUsize = AtomicUsize::new(0);

/// Sets the hook every later encode reports to, or removes it with `None`.
///
/// The hook and the step counters are process-wide: encodes running at the same time, on several
/// threads, report to the same hook and share the same counters, so their reports interleave and
/// cannot be told apart. Follow one encode at a time. A per-encode hook on
/// [`EncoderConfig`](crate::encoder::EncoderConfig) could be added if concurrent encodes need
/// following separately.
///
/// With no hook set, the encoder only reads one atomic flag per step.
pub fn set_progress_hook(hook: Option<ProgressHook>) {
    let mut slot = HOOK.lock().unwrap_or_else(|e| e.into_inner());
    HAS_HOOK.store(hook.is_some(), Ordering::Release);
    *slot = hook;
}

pub(crate) fn begin(stage: Stage, total: usize) {
    if !HAS_HOOK.load(Ordering::Acquire) {
        return;
    }
    *STAGE.lock().unwrap_or_else(|e| e.into_inner()) = stage;
    DONE.store(0, Ordering::Relaxed);
    TOTAL.store(total, Ordering::Relaxed);
    report(stage, 0, total);
}

pub(crate) fn tick() {
    if !HAS_HOOK.load(Ordering::Acquire) {
        return;
    }
    let done = DONE.fetch_add(1, Ordering::Relaxed) + 1;
    let stage = *STAGE.lock().unwrap_or_else(|e| e.into_inner());
    report(stage, done, TOTAL.load(Ordering::Relaxed));
}

fn report(stage: Stage, done: usize, total: usize) {
    if let Some(hook) = HOOK.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        hook(stage, done, total);
    }
}
