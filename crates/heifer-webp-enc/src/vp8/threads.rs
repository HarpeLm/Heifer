//! Work shared between threads, with results that do not depend on their number.

use std::sync::Mutex;

/// Calls `f` on every item, on up to `threads` threads which take the items in order.
pub fn for_each_item<I, F>(items: I, threads: usize, f: F)
where
    I: Iterator + Send,
    F: Fn(I::Item) + Sync,
{
    if threads <= 1 {
        items.for_each(f);
        return;
    }
    let items = Mutex::new(items);
    let work = || {
        loop {
            // The lock is released before the work starts.
            let item = items.lock().unwrap_or_else(|e| e.into_inner()).next();
            let Some(item) = item else { break };
            f(item);
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads {
            s.spawn(work);
        }
        work();
    });
}
