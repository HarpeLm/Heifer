//! Independent jobs shared by several threads.

use std::sync::{Mutex, PoisonError};

use crate::error::Error;

/// The number of threads to use for `items` jobs on `pixels` pixels, at most `most` (0: every
/// core).
pub(crate) fn threads(most: usize, items: usize, pixels: usize) -> usize {
    let available = std::thread::available_parallelism().map_or(1, |count| count.get());
    let most = if most == 0 {
        available
    } else {
        most.min(available)
    };
    // Below 64K pixels, a thread costs more than its share of the work.
    most.min(items).min(1 + pixels / 65536).max(1)
}

/// Runs `job` on every item with `threads` threads, each with its own `state`.
pub(crate) fn for_each<I: Send, S>(
    threads: usize,
    items: impl Iterator<Item = I> + Send,
    state: impl Fn() -> S + Sync,
    job: impl Fn(&mut S, I) -> Result<(), Error> + Sync,
) -> Result<(), Error> {
    if threads <= 1 {
        let mut state = state();
        return items.into_iter().try_for_each(|item| job(&mut state, item));
    }
    let items = Mutex::new(items.fuse());
    let work = || {
        let mut state = state();
        loop {
            let item = items.lock().unwrap_or_else(PoisonError::into_inner).next();
            match item {
                Some(item) => job(&mut state, item)?,
                None => return Ok(()),
            }
        }
    };
    std::thread::scope(|scope| {
        let others: Vec<_> = (1..threads).map(|_| scope.spawn(work)).collect();
        let mut result = work();
        for other in others {
            let other = other
                .join()
                .unwrap_or(Err(Error::Corrupt("a thread stopped")));
            result = result.and(other);
        }
        result
    })
}
