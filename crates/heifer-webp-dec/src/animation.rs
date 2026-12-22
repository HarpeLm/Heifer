//! Animations: the `ANIM` and `ANMF` chunks (RFC 9649 §2.7.1.1).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};

use heifer_core::{DecodeControl, DecodeProgress};

use crate::container::{Bitstream, Frame, WebpFile};
use crate::{Error, check_size, decode_picture, vp8};

/// What an animation shows at one time: the whole canvas, with every frame so far drawn on it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AnimationFrame {
    /// Time to show it, in milliseconds.
    pub duration_ms: u32,
    /// Pixels in rows, 4 bytes each: red, green, blue, alpha, not premultiplied.
    pub rgba: Vec<u8>,
}

/// Decodes and composes the frames of `file`, in display order. A still image gives a single one.
///
/// The canvas starts transparent, and is transparent again where a frame was disposed: this ignores
/// [`Animation::background`], as libwebp does by default, and gives the same pixels. The frames
/// come once, whatever [`Animation::loop_count`].
///
/// This only checks that the canvas has at most `max_pixels` pixels, and copies the compressed
/// data. Decoding starts with the iteration, on up to `threads` threads (0 uses all available
/// cores), a limited number of frames ahead; the result is the same with any number of threads.
/// `control` can cancel it, and is told about each frame returned.
///
/// [`Animation::background`]: crate::container::Animation::background
/// [`Animation::loop_count`]: crate::container::Animation::loop_count
pub fn frames(
    file: &WebpFile,
    max_pixels: u64,
    threads: usize,
    control: &DecodeControl,
) -> Result<AnimationFrames, Error> {
    check_size(file, max_pixels)?;
    let canvas = Rect {
        x: 0,
        y: 0,
        width: file.width as usize,
        height: file.height as usize,
    };
    let mut placements: Vec<Placement> = Vec::with_capacity(file.frames.len());
    for frame in &file.frames {
        let rect = Rect::of(frame);
        let key = match placements.last() {
            None => true,
            Some(last) => {
                (rect == canvas && !(frame.blend && frame.has_alpha()?))
                    || (last.dispose && (last.rect == canvas || last.key))
            }
        };
        placements.push(Placement {
            rect,
            key,
            // The pixels of a lossy frame without alpha are all opaque.
            blend: frame.blend
                && (frame.alpha.is_some() || matches!(frame.bitstream, Bitstream::Lossless(_))),
            dispose: frame.dispose,
            duration_ms: frame.duration_ms,
        });
    }
    let pictures: VecDeque<Picture> = file.frames.iter().map(Picture::new).collect();

    let areas = || placements.iter().map(|p| p.rect.width * p.rect.height);
    let total = areas().fold(0, usize::saturating_add);
    let threads = vp8::available(threads).clamp(1, total / PIXELS_PER_THREAD + 1);
    let largest = areas().max().unwrap_or(1);
    let ahead = (2 * threads).min(AHEAD_BYTES / (BYTES_PER_PIXEL * largest));
    let workers = threads.min(pictures.len()).min(ahead).max(1);
    Ok(AnimationFrames {
        canvas,
        placements,
        drawn: Vec::new(),
        next: 0,
        pictures,
        max_pixels,
        workers,
        threads: threads / workers,
        ahead,
        pool: None,
        control: control.clone(),
    })
}

/// The canvas with only the first frame, whose pixels are given, drawn on it.
pub(crate) fn first_canvas(file: &WebpFile, pixels: Vec<u8>) -> Vec<u8> {
    let (width, height) = (file.width as usize, file.height as usize);
    let rect = Rect::of(&file.frames[0]);
    if (rect.width, rect.height) == (width, height) {
        return pixels;
    }
    let mut canvas = vec![0; 4 * width * height];
    let rows = pixels.chunks_exact(4 * rect.width);
    for (row, new) in rect.rows(&mut canvas, width).zip(rows) {
        row.copy_from_slice(new);
    }
    canvas
}

/// Pixels of an animation that make starting one more thread worth it.
const PIXELS_PER_THREAD: usize = 1 << 16;

/// Most memory for the frames decoded ahead.
const AHEAD_BYTES: usize = 1 << 29;

/// Memory for a pixel of a frame being decoded: RGBA, and the alpha plane of a lossy frame.
const BYTES_PER_PIXEL: usize = 5;

/// Part of the canvas.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Rect {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

impl Rect {
    fn of(frame: &Frame) -> Self {
        Self {
            x: frame.x as usize,
            y: frame.y as usize,
            width: frame.width as usize,
            height: frame.height as usize,
        }
    }

    /// The rows of the rectangle in the pixels of the canvas.
    fn rows<'a>(
        &self,
        canvas: &'a mut [u8],
        canvas_width: usize,
    ) -> impl Iterator<Item = &'a mut [u8]> {
        let (start, len) = (4 * self.x, 4 * self.width);
        (canvas.chunks_exact_mut(4 * canvas_width))
            .skip(self.y)
            .take(self.height)
            .map(move |row| &mut row[start..start + len])
    }
}

/// How to draw a frame.
struct Placement {
    rect: Rect,
    /// Whether nothing of the frames before is left to see: they were all disposed, or this frame
    /// covers them. Its pixels are then stored as they are.
    key: bool,
    blend: bool,
    dispose: bool,
    duration_ms: u32,
}

/// The compressed data of a frame. Owned, for the threads that decode it.
struct Picture {
    size: (u32, u32),
    lossless: bool,
    data: Vec<u8>,
    alpha: Option<Vec<u8>>,
}

impl Picture {
    fn new(frame: &Frame) -> Self {
        let (lossless, data) = match frame.bitstream {
            Bitstream::Lossy(data) => (false, data),
            Bitstream::Lossless(data) => (true, data),
        };
        Self {
            size: (frame.width, frame.height),
            lossless,
            data: data.to_vec(),
            alpha: frame.alpha.map(<[u8]>::to_vec),
        }
    }

    fn decode(&self, max_pixels: u64, threads: usize) -> Result<Vec<u8>, Error> {
        let bitstream = if self.lossless {
            Bitstream::Lossless(&self.data)
        } else {
            Bitstream::Lossy(&self.data)
        };
        decode_picture(
            bitstream,
            self.alpha.as_deref(),
            self.size,
            max_pixels,
            threads,
        )
    }
}

type Pixels = Result<Vec<u8>, Error>;

/// Threads that decode frames ahead of the one shown.
struct Pool {
    /// Frames to decode, and where to send their pixels. The threads end when it is dropped.
    jobs: Sender<(Picture, Sender<Pixels>)>,
    /// The frames sent to the threads, in display order.
    pending: VecDeque<Receiver<Pixels>>,
    /// Makes the threads skip the frames that nobody waits for any more.
    stopped: Arc<AtomicBool>,
}

impl Pool {
    /// Starts up to `workers` threads; `None` if the system refuses them all.
    fn new(workers: usize, max_pixels: u64, threads: usize) -> Option<Self> {
        let (jobs, queue) = channel::<(Picture, Sender<Pixels>)>();
        let queue = Arc::new(Mutex::new(queue));
        let stopped = Arc::new(AtomicBool::new(false));
        let started = (0..workers).filter(|_| {
            let (queue, stopped) = (Arc::clone(&queue), Arc::clone(&stopped));
            let work = move || {
                loop {
                    let job = queue.lock().unwrap_or_else(PoisonError::into_inner).recv();
                    let Ok((picture, pixels)) = job else { return };
                    if stopped.load(Ordering::Relaxed) {
                        return;
                    }
                    // Fails when the iterator is gone.
                    let _ = pixels.send(picture.decode(max_pixels, threads));
                }
            };
            std::thread::Builder::new().spawn(work).is_ok()
        });
        (started.count() > 0).then_some(Self {
            jobs,
            pending: VecDeque::new(),
            stopped,
        })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

/// The composed frames of an animation, decoded as the iterator advances (see [`frames`]).
///
/// After an error, the iterator ends.
pub struct AnimationFrames {
    canvas: Rect,
    placements: Vec<Placement>,
    /// What the next frame is drawn on. Empty when it is all transparent, or not used.
    drawn: Vec<u8>,
    /// Index of the next frame to return.
    next: usize,
    /// The frames not decoded yet, nor sent to the pool.
    pictures: VecDeque<Picture>,
    max_pixels: u64,
    /// Frames decoded at the same time, and the threads that each one uses.
    workers: usize,
    threads: usize,
    /// Most frames in the pool, being decoded or waiting to be drawn.
    ahead: usize,
    pool: Option<Pool>,
    control: DecodeControl,
}

impl Iterator for AnimationFrames {
    type Item = Result<AnimationFrame, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next == self.placements.len() {
            return None;
        }
        let result = self.next_pixels().map(|pixels| {
            let duration_ms = self.placements[self.next].duration_ms;
            let rgba = self.draw(pixels);
            self.next += 1;
            AnimationFrame { duration_ms, rgba }
        });
        if result.is_ok() {
            let progress = DecodeProgress::new(self.next, self.placements.len());
            self.control.report_progress(progress);
        } else {
            self.next = self.placements.len();
        }
        if self.next == self.placements.len() {
            self.pool = None;
        }
        Some(result)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.placements.len() - self.next;
        // Fewer after an error.
        (left.min(1), Some(left))
    }
}

impl AnimationFrames {
    /// The pixels of the next frame alone.
    fn next_pixels(&mut self) -> Pixels {
        let check = |control: &DecodeControl| match control.is_cancelled() {
            true => Err(Error::Cancelled),
            false => Ok(()),
        };
        check(&self.control)?;
        if self.workers > 1 && self.pool.is_none() {
            self.pool = Pool::new(self.workers, self.max_pixels, self.threads);
        }
        let pixels = if let Some(pool) = &mut self.pool {
            while pool.pending.len() < self.ahead
                && let Some(picture) = self.pictures.pop_front()
            {
                let (sender, receiver) = channel();
                pool.pending.push_back(receiver);
                // Cannot fail: the threads wait for jobs as long as `jobs` exists.
                let _ = pool.jobs.send((picture, sender));
            }
            let next = pool.pending.pop_front().and_then(|next| next.recv().ok());
            next.expect("a thread decoding a frame panicked")?
        } else {
            let picture = self.pictures.pop_front().expect("one for each placement");
            picture.decode(self.max_pixels, self.workers * self.threads)?
        };
        check(&self.control)?;
        Ok(pixels)
    }

    /// Draws the pixels of the next frame, and returns the whole canvas.
    fn draw(&mut self, pixels: Vec<u8>) -> Vec<u8> {
        let placement = &self.placements[self.next];
        let rect = placement.rect;
        let canvas = if placement.key && rect == self.canvas {
            pixels
        } else {
            let mut canvas = std::mem::take(&mut self.drawn);
            if canvas.is_empty() {
                canvas = vec![0; 4 * self.canvas.width * self.canvas.height];
            }
            // Where the frame before was disposed there is nothing to blend with. Blending with
            // transparent pixels would round the colours, which libwebp does elsewhere only.
            let disposed = self.next.checked_sub(1).map(|last| &self.placements[last]);
            let disposed = disposed.filter(|last| last.dispose).map(|last| last.rect);
            let rows = rect.rows(&mut canvas, self.canvas.width);
            for (y, (row, new)) in rows.zip(pixels.chunks_exact(4 * rect.width)).enumerate() {
                if placement.key || !placement.blend {
                    row.copy_from_slice(new);
                    continue;
                }
                let disposed = disposed.filter(|d| (d.y..d.y + d.height).contains(&(rect.y + y)));
                let columns = disposed.map_or(0..0, |d| {
                    let column = |x: usize| 4 * x.saturating_sub(rect.x).min(rect.width);
                    column(d.x)..column(d.x + d.width)
                });
                blend(&mut row[..columns.start], &new[..columns.start]);
                blend(&mut row[columns.end..], &new[columns.end..]);
                row[columns.clone()].copy_from_slice(&new[columns]);
            }
            canvas
        };
        // A key frame does not need the canvas: it covers it, or everything was disposed.
        if (self.placements.get(self.next + 1)).is_some_and(|next| !next.key) {
            self.drawn = canvas.clone();
            if placement.dispose {
                for row in rect.rows(&mut self.drawn, self.canvas.width) {
                    row.fill(0);
                }
            }
        }
        canvas
    }
}

/// Pixels blended at a time.
const LANES: usize = 8;

/// `2^24 / i`, to divide by the alpha of a blended pixel.
const INVERSE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 1;
    while i < 256 {
        table[i] = (1 << 24) / i as u32;
        i += 1;
    }
    table
};

/// Draws `new` over the pixels of `row`, with the rounding of libwebp.
fn blend(row: &mut [u8], new: &[u8]) {
    let (chunks, rest) = row.as_chunks_mut::<{ 4 * LANES }>();
    let (new_chunks, new_rest) = new.as_chunks::<{ 4 * LANES }>();
    for (row, new) in chunks.iter_mut().zip(new_chunks) {
        blend_chunk(row, new);
    }
    if !rest.is_empty() {
        let (mut row, mut new) = ([0; 4 * LANES], [0; 4 * LANES]);
        row[..rest.len()].copy_from_slice(rest);
        new[..rest.len()].copy_from_slice(new_rest);
        blend_chunk(&mut row, &new);
        rest.copy_from_slice(&row[..rest.len()]);
    }
}

#[inline(always)]
fn blend_chunk(row: &mut [u8; 4 * LANES], new: &[u8; 4 * LANES]) {
    let load = |bytes: &[u8; 4 * LANES]| -> [u32; LANES] {
        std::array::from_fn(|i| {
            u32::from_le_bytes([
                bytes[4 * i],
                bytes[4 * i + 1],
                bytes[4 * i + 2],
                bytes[4 * i + 3],
            ])
        })
    };
    let source = load(new);
    if source.iter().fold(u32::MAX, |all, px| all & px) >> 24 == 255 {
        *row = *new;
        return;
    }
    if source.iter().fold(0, |any, px| any | px) >> 24 == 0 {
        return;
    }
    let below = load(row);
    // How much of the pixel below stays, and the alpha of the result.
    let (mut kept, mut inverse) = ([0; LANES], [0; LANES]);
    for i in 0..LANES {
        let alpha = source[i] >> 24;
        kept[i] = ((below[i] >> 24) * (256 - alpha)) >> 8;
        inverse[i] = INVERSE[(alpha + kept[i]) as usize & 0xFF];
    }
    let mut out = [0; LANES];
    for i in 0..LANES {
        let (new, old) = (source[i], below[i]);
        let alpha = new >> 24;
        let channel = |shift: u32| {
            let sum = (new >> shift & 0xFF) * alpha + (old >> shift & 0xFF) * kept[i];
            // Fits in 32 bits: the sum is at most 255 times the alpha of the result.
            sum.wrapping_mul(inverse[i]) >> 24
        };
        let blended = channel(0) | channel(8) << 8 | channel(16) << 16 | (alpha + kept[i]) << 24;
        out[i] = if alpha == 0 { old } else { blended };
        out[i] = if alpha == 255 { new } else { out[i] };
    }
    for (row, out) in row.as_chunks_mut::<4>().0.iter_mut().zip(out) {
        *row = out.to_le_bytes();
    }
}
