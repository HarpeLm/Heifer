//! Independent jobs shared by several threads.

use std::sync::{Mutex, PoisonError};

use crate::error::Error;

/// The most threads that are useful for an image of `pixels` pixels. The limits on memory count
/// the buffers of so many, whatever the number of cores.
pub(crate) fn most_threads(pixels: usize) -> usize {
    // Below 64K pixels, a thread costs more than its share of the work. Fuzzing only has small
    // images, and must use several threads too.
    let part = if cfg!(fuzzing) { 1 << 8 } else { 1 << 16 };
    (1 + pixels / part).min(16)
}

/// The number of threads to use for an image of `pixels` pixels, at most `most` (0: every core).
pub(crate) fn threads(most: usize, pixels: usize) -> usize {
    let available = std::thread::available_parallelism().map_or(1, |count| count.get());
    let most = if most == 0 {
        available
    } else {
        most.min(available)
    };
    most.min(most_threads(pixels))
}

/// Calls `job` on every item that `next` gives, with `threads` threads, each with its own `state`.
/// The items come in order, one thread at a time. The error is that of the first item that has one,
/// as with a single thread.
pub(crate) fn for_each<S, I>(
    threads: usize,
    state: impl Fn() -> S + Sync,
    mut next: impl FnMut(&mut S) -> Option<I> + Send,
    job: impl Fn(&mut S, I) -> Result<(), Error> + Sync,
) -> Result<(), Error> {
    if threads <= 1 {
        let mut state = state();
        while let Some(item) = next(&mut state) {
            job(&mut state, item)?;
        }
        return Ok(());
    }
    // The number of the next item, or none after the last one.
    let items = Mutex::new((Some(0), next));
    let failure: Mutex<Option<(usize, Error)>> = Mutex::new(None);
    let work = || {
        let mut state = state();
        loop {
            let (index, item) = {
                let mut items = items.lock().unwrap_or_else(PoisonError::into_inner);
                let (number, next) = &mut *items;
                let Some(index) = *number else {
                    return;
                };
                let item = next(&mut state);
                *number = item.is_some().then_some(index + 1);
                let Some(item) = item else {
                    return;
                };
                (index, item)
            };
            if let Err(error) = job(&mut state, item) {
                // The items before this one are done, or another thread works on them.
                items.lock().unwrap_or_else(PoisonError::into_inner).0 = None;
                let mut failure = failure.lock().unwrap_or_else(PoisonError::into_inner);
                if failure.as_ref().is_none_or(|(first, _)| index < *first) {
                    *failure = Some((index, error));
                }
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            // Without another thread, this one does the work.
            _ = std::thread::Builder::new().spawn_scoped(scope, work);
        }
        work();
    });
    let failure = failure.into_inner().unwrap_or_else(PoisonError::into_inner);
    failure.map_or(Ok(()), |(_, error)| Err(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_error_wins() {
        let name = |item: usize| if item == 5 { "first" } else { "other" };
        for threads in [1, 2, 4] {
            for _ in 0..50 {
                let mut items = 0..1000;
                let result = for_each(
                    threads,
                    || (),
                    |()| items.next(),
                    |(), item| {
                        if item == 5 {
                            // Later than the other ones.
                            std::thread::yield_now();
                        }
                        if item < 5 {
                            Ok(())
                        } else {
                            Err(Error::Corrupt(name(item)))
                        }
                    },
                );
                assert_eq!(result, Err(Error::Corrupt("first")));
            }
            let mut items = 0..1000;
            let sum = std::sync::atomic::AtomicUsize::new(0);
            let add = |(): &mut (), item| {
                sum.fetch_add(item, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            };
            assert_eq!(for_each(threads, || (), |()| items.next(), add), Ok(()));
            assert_eq!(sum.into_inner(), 499_500);
        }
    }
}
