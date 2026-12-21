//! Splitting work between threads, with results that do not depend on their number.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The number of threads that a setting of `threads` means: `0` is one per core, WASM has one.
pub(crate) fn effective(threads: usize) -> usize {
    if cfg!(target_arch = "wasm32") {
        return 1;
    }
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    if threads == 0 {
        available
    } else {
        threads.min(available)
    }
}

/// `f(0)`, `f(1)`... `f(count - 1)`, computed by up to `workers` threads.
pub(crate) fn map<T: Send>(count: usize, workers: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    if workers <= 1 || count <= 1 {
        return (0..count).map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= count {
                return done;
            }
            done.push((i, f(i)));
        }
    };
    let mut results = std::thread::scope(|s| {
        let others: Vec<_> = (1..workers.min(count)).map(|_| s.spawn(work)).collect();
        let mut all = work();
        for handle in others {
            // A panic in a worker is a bug of this crate: let it out unchanged.
            all.extend(
                handle
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p)),
            );
        }
        all
    });
    results.sort_unstable_by_key(|r| r.0);
    results.into_iter().map(|r| r.1).collect()
}

/// Calls `f` with the number and the pixels of each row.
pub(super) fn rows(
    px: &mut [u32],
    width: usize,
    workers: usize,
    f: impl Fn(usize, &mut [u32]) + Sync,
) {
    const ROWS: usize = 32;
    let bands: Vec<_> = px.chunks_mut(ROWS * width).map(Mutex::new).collect();
    map(bands.len(), workers, |i| {
        // Each band is locked once, by the thread that got its number.
        let mut band = bands[i].lock().unwrap_or_else(|e| e.into_inner());
        for (j, row) in band.chunks_mut(width).enumerate() {
            f(i * ROWS + j, row);
        }
    });
}
