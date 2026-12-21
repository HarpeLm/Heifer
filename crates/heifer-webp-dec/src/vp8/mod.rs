//! Lossy bitstream: VP8 key frames (RFC 6386).

mod bool_reader;
mod color;
mod filter;
mod header;
mod parse;
// Internal, shared with the `heifer-webp-enc` encoder so that it predicts and reconstructs exactly
// as this decoder does.
#[doc(hidden)]
pub mod predict;
mod recon;
#[doc(hidden)]
pub mod tables;
#[doc(hidden)]
pub mod transform;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use crate::Error;
use header::Header;
use parse::{ModeParser, Row, TokenParser, parsers};
use recon::{Band, Border, Reconstructor, RowContext};

/// A decoded lossy picture: 8-bit BT.601 limited-range planes, with chroma at half resolution
/// (4:2:0), rounded up.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct YuvImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Luma, `width` samples per row.
    pub y: Vec<u8>,
    /// Blue-difference chroma, `width.div_ceil(2)` samples per row.
    pub u: Vec<u8>,
    /// Red-difference chroma, like `u`.
    pub v: Vec<u8>,
}

/// Macroblocks that make starting one more thread worth it.
const MACROBLOCKS_PER_THREAD: usize = 120;

/// More threads than this only wait: a single one can read the coefficients, and by then the others
/// keep up with it.
const MAX_THREADS: usize = 6;

/// Decodes the payload of a `VP8 ` chunk on all available cores. Pictures of more than
/// `max_pixels` pixels are refused before anything is allocated for them.
pub fn decode(data: &[u8], max_pixels: u64) -> Result<YuvImage, Error> {
    decode_with_threads(data, max_pixels, 0)
}

/// Like [`decode`], on up to `threads` threads; 0 uses all available cores. The picture is the same
/// with any number of threads.
pub fn decode_with_threads(
    data: &[u8],
    max_pixels: u64,
    threads: usize,
) -> Result<YuvImage, Error> {
    let header = Header::parse(data, max_pixels)?;
    let (width, height) = (header.width, header.height);
    let (mb_width, mb_height) = (width.div_ceil(16), height.div_ceil(16));
    let chroma = [width.div_ceil(2), height.div_ceil(2)];
    let mut image = YuvImage {
        width: width as u32,
        height: height as u32,
        y: vec![0; width * height],
        u: vec![0; chroma[0] * chroma[1]],
        v: vec![0; chroma[0] * chroma[1]],
    };
    let threads = available(threads)
        .min(mb_width * mb_height / MACROBLOCKS_PER_THREAD)
        .min(mb_height)
        .clamp(1, MAX_THREADS);
    // Threads work on consecutive rows, and the first of these rows reads the border of one more.
    let borders: Vec<Border> = (0..=threads).map(|_| Border::new(mb_width)).collect();
    let simple_filter = header.simple_filter;
    let (modes, tokens) = parsers(header);
    let shared = Shared {
        mb_width,
        mb_height,
        widths: [width, chroma[0]],
        simple_filter,
        borders: &borders,
        // Some rows in advance keep the other threads busy when parsing is uneven.
        max_queue: 2 * threads - 1,
        stopped: AtomicBool::new(false),
        ready: Condvar::new(),
        state: Mutex::new(State {
            modes: Some(modes),
            modes_left: mb_height,
            tokens: Some(tokens),
            with_modes: VecDeque::new(),
            parsed: VecDeque::new(),
            spare: Vec::new(),
            started: 0,
            waiting: 0,
            error: None,
            rest: [&mut image.y, &mut image.u, &mut image.v],
        }),
    };
    if threads == 1 {
        shared.work();
    } else {
        std::thread::scope(|scope| {
            for _ in 1..threads {
                scope.spawn(|| shared.work());
            }
            shared.work();
        });
    }
    let state = shared
        .state
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    match state.error {
        Some(error) => Err(error),
        None => Ok(image),
    }
}

/// The number of threads that `threads` asks for: 0 means all available cores.
pub(crate) fn available(threads: usize) -> usize {
    if cfg!(target_arch = "wasm32") {
        // No threads there: asking for some would panic.
        1
    } else if threads == 0 {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    } else {
        threads
    }
}

/// What the threads decoding a picture share. Rows go through three steps: reading the modes, then
/// the coefficients, which only one thread at a time can do, then reconstructing and filtering,
/// which many can. Each thread takes the next thing to do.
struct Shared<'a, 'p> {
    mb_width: usize,
    mb_height: usize,
    /// Picture width in luma and in chroma pixels.
    widths: [usize; 2],
    simple_filter: bool,
    /// Row `y` fills border `y % borders.len()`.
    borders: &'a [Border],
    /// Most rows waiting for a step.
    max_queue: usize,
    /// Set when a thread fails, for those that wait for it.
    stopped: AtomicBool,
    ready: Condvar,
    state: Mutex<State<'a, 'p>>,
}

struct State<'a, 'p> {
    /// Taken by the thread that reads modes.
    modes: Option<ModeParser<'a>>,
    /// How many rows are left to it.
    modes_left: usize,
    /// Taken by the thread that reads coefficients.
    tokens: Option<TokenParser<'a>>,
    /// Rows whose modes are read, then those whose coefficients are too.
    with_modes: VecDeque<Row>,
    parsed: VecDeque<Row>,
    /// Rows to reuse.
    spare: Vec<Row>,
    /// How many rows threads have started to reconstruct.
    started: usize,
    /// How many threads wait for `ready`.
    waiting: usize,
    error: Option<Error>,
    /// The planes, from the first line of the next row to take.
    rest: [&'p mut [u8]; 3],
}

/// Stops the other threads if this one panics: they would wait for its row forever.
struct StopOnPanic<'s, 'a, 'p>(&'s Shared<'a, 'p>);

impl Drop for StopOnPanic<'_, '_, '_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.stopped.store(true, Ordering::Relaxed);
            // Taking the lock makes sure that no thread is between its check and its wait.
            drop(self.0.lock());
            self.0.ready.notify_all();
        }
    }
}

impl<'a, 'p> Shared<'a, 'p> {
    fn lock(&self) -> MutexGuard<'_, State<'a, 'p>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Decodes rows until there are none left.
    fn work(&self) {
        let _guard = StopOnPanic(self);
        let mut reconstructor = Reconstructor::new();
        let stopped = || self.stopped.load(Ordering::Relaxed);
        let mut state = self.lock();
        while !stopped() {
            // The coefficients come first: they take the longest of what one thread has to do.
            let (tokens_ready, modes_ready) = (
                !state.with_modes.is_empty() && state.parsed.len() < self.max_queue,
                state.modes_left > 0 && state.with_modes.len() < self.max_queue,
            );
            if let Some(mut tokens) = state.tokens.take_if(|_| tokens_ready)
                && let Some(mut row) = state.with_modes.pop_front()
            {
                drop(state);
                let result = tokens.parse_row(&mut row);
                state = self.lock();
                state.tokens = Some(tokens);
                state.parsed.push_back(row);
                self.step_done(&mut state, result);
            } else if let Some(mut modes) = state.modes.take_if(|_| modes_ready) {
                state.modes_left -= 1;
                let row = state.spare.pop();
                drop(state);
                let mut row = row.unwrap_or_else(|| Row::new(self.mb_width));
                let result = modes.parse_row(&mut row);
                state = self.lock();
                state.modes = Some(modes);
                state.with_modes.push_back(row);
                self.step_done(&mut state, result);
            } else if let Some(row) = state.parsed.pop_front() {
                let mb_y = state.started;
                state.started += 1;
                if state.started == self.mb_height && state.waiting > 0 {
                    self.ready.notify_all();
                }
                let band = self.next_band(&mut state, mb_y);
                drop(state);
                let border = |y: usize| &self.borders[y % self.borders.len()];
                let context = RowContext {
                    mb_y,
                    mb_width: self.mb_width,
                    simple_filter: self.simple_filter,
                    above: mb_y.checked_sub(1).map(border),
                    below: border(mb_y),
                };
                reconstructor.row(&context, &row, band, stopped);
                state = self.lock();
                state.spare.push(row);
            } else if state.started == self.mb_height {
                return;
            } else {
                state.waiting += 1;
                state = (self.ready.wait(state)).unwrap_or_else(PoisonError::into_inner);
                state.waiting -= 1;
            }
        }
    }

    /// Wakes a thread up for the row that a parser has just finished, or stops all of them if it
    /// failed.
    fn step_done(&self, state: &mut State<'a, 'p>, result: Result<(), Error>) {
        if let Err(error) = result {
            state.error = Some(error);
            self.stopped.store(true, Ordering::Relaxed);
            self.ready.notify_all();
        } else if state.waiting > 0 {
            self.ready.notify_one();
        }
    }

    /// Takes the lines that row `mb_y` writes from the rest of the planes.
    fn next_band(&self, state: &mut State<'a, 'p>, mb_y: usize) -> Band<'p> {
        let mut plane = 0;
        let planes = state.rest.each_mut().map(|rest| {
            let (mb_size, width) = [(16, self.widths[0]), (8, self.widths[1])][plane.min(1)];
            plane += 1;
            let mut lines = mb_size;
            if mb_y == 0 {
                lines -= filter::OVERLAP;
            }
            if mb_y + 1 == self.mb_height {
                lines = usize::MAX / width;
            }
            let rest_now = std::mem::take(rest);
            let (band, after) = rest_now.split_at_mut((lines * width).min(rest_now.len()));
            *rest = after;
            band
        });
        Band {
            planes,
            widths: self.widths,
        }
    }
}
