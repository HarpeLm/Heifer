//! Decoding several pictures of a sequence at once, each on its own thread and in order, while
//! those that refer to it read the lines that are finished (as FFmpeg's frame threads do).
//!
//! A thread that needs lines that are not there yet waits for them. It never waits for long:
//! pictures only refer to those before them, which the threads take first.

use std::any::Any;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use crate::Error;
use crate::filters::FilterInfo;
use crate::inter::{Lines, MotionField};
use crate::params::Sps;
use crate::recon::{
    CropWindow, DecodedFrame, DecodedFrameView, Frame, Frame8, PlaneSample, ReconFrame,
};

/// Lines of luma in a band: as many as the largest CTB, and as the filters do at once.
const BAND: u32 = 64;
/// Lines that the first band lacks: once a row of CTBs is decoded, its last ones still wait for the
/// filters.
const LATE: u32 = 10;
/// Lines of the band before that a band starts with, more than the filters read around a sample:
/// each line of a block is then made from a single one.
const MORE: u32 = 8;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lets a number of threads work at once: one that waits for another gives its place to a third.
#[derive(Debug, Default)]
pub(crate) struct Places {
    /// Places that are free, and the pictures whose threads want one.
    state: Mutex<(usize, Vec<u64>)>,
    changed: Condvar,
}

impl Places {
    pub(crate) fn new(count: usize) -> Self {
        Self {
            state: Mutex::new((count, Vec::new())),
            changed: Condvar::new(),
        }
    }

    /// Waits for a place for the thread of picture `number`: the first pictures go before the others,
    /// that wait for them.
    fn take(&self, number: u64) {
        let mut state = lock(&self.state);
        state.1.push(number);
        while state.0 == 0 || state.1.iter().any(|&other| other < number) {
            let waited = self.changed.wait(state);
            state = waited.unwrap_or_else(PoisonError::into_inner);
        }
        state.0 -= 1;
        state.1.retain(|&other| other != number);
        if state.0 > 0 && !state.1.is_empty() {
            self.changed.notify_all();
        }
    }

    fn give(&self) {
        let mut state = lock(&self.state);
        state.0 += 1;
        if !state.1.is_empty() {
            self.changed.notify_all();
        }
    }
}

/// The place of the thread that decodes a picture, given back when dropped.
#[derive(Debug)]
pub(crate) struct Place {
    places: Arc<Places>,
    number: u64,
}

impl Place {
    pub(crate) fn take(places: &Arc<Places>, number: u64) -> Self {
        places.take(number);
        Self {
            places: Arc::clone(places),
            number,
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.places.give();
    }
}

/// Pictures of their lines, one for each band.
type BandsOf<F> = Vec<OnceLock<F>>;

/// The memory of pictures of one format that are gone, for the next ones: asking the system for it
/// each time takes longer than to fill it.
#[derive(Debug, Default)]
pub(crate) struct Spare {
    narrow: SpareOf<Frame8>,
    wide: SpareOf<Frame>,
}

#[derive(Debug, Default)]
struct SpareOf<F> {
    /// The size and the format of the pictures, without any sample.
    format: F,
    bands: Mutex<Vec<F>>,
    whole: Mutex<Vec<F>>,
}

impl Spare {
    pub(crate) fn new(sps: &Sps) -> Self {
        let mut spare = Self::default();
        spare.narrow.format.reset(sps, false);
        spare.wide.format.reset(sps, false);
        spare
    }

    /// The size and the format of the pictures, without any sample.
    pub(crate) fn format(&self) -> &Frame {
        &self.wide.format
    }

    /// Takes back what [`RowsPicture::to_decoded`] returned.
    pub(crate) fn take_back(&self, picture: DecodedFrame) {
        match picture {
            DecodedFrame::U8(frame) => lock(&self.narrow.whole).push(frame),
            DecodedFrame::U16(frame) => lock(&self.wide.whole).push(frame),
        }
    }
}

/// `format` with the memory of another picture, if there are `spare` ones.
fn emptied<F: ReconFrame + Clone>(spare: &Mutex<Vec<F>>, format: &F) -> F {
    let last = lock(spare).pop();
    let mut picture = last.unwrap_or_else(|| format.clone());
    picture.planes_mut().iter_mut().for_each(Vec::clear);
    picture
}

/// The bands of a picture, in 8 bits when its samples have no more.
#[derive(Debug)]
pub(crate) enum AllBands {
    Narrow(BandsOf<Frame8>),
    Wide(BandsOf<Frame>),
}

fn is_there<T>(bands: &BandsOf<T>, at: usize) -> bool {
    bands.get(at).is_none_or(|band| band.get().is_some())
}

/// Copies the bands from `first` on that are finished, and returns the first one that is not.
fn copy_bands<F>(bands: &BandsOf<F>, first: usize, copy: impl Fn(usize) -> Option<F>) -> usize {
    let mut at = first;
    while let (Some(band), Some(lines)) = (bands.get(at), copy(at)) {
        let _ = band.set(lines);
        at += 1;
    }
    at
}

/// A filtered picture at its coded size, that others may refer to before it is whole.
#[derive(Debug)]
pub(crate) struct RowsPicture {
    pub(crate) spare: Arc<Spare>,
    /// Lines of each component in a band, and those that the first one lacks.
    band: [u32; 3],
    late: [u32; 3],
    /// Lines that the others have twice.
    more: [u32; 3],
    bands: AllBands,
    pub(crate) motion: MotionField,
    /// Whether nothing more will come.
    closed: Mutex<bool>,
    changed: Condvar,
}

impl RowsPicture {
    pub(crate) fn new(sps: &Sps, poc: i32, spare: Arc<Spare>) -> Self {
        let (width, height) = (
            sps.pic_width_in_luma_samples,
            sps.pic_height_in_luma_samples,
        );
        let sh = sps.chroma_subsampling().1;
        Self {
            band: [BAND, BAND / sh, BAND / sh],
            late: [LATE, LATE / sh, LATE / sh],
            more: [MORE, MORE / sh, MORE / sh],
            bands: {
                let count = 0..(height + LATE).div_ceil(BAND);
                if spare.format().bit_depth == [8; 2] {
                    AllBands::Narrow(count.map(|_| OnceLock::new()).collect())
                } else {
                    AllBands::Wide(count.map(|_| OnceLock::new()).collect())
                }
            },
            spare,
            motion: MotionField::by_lines(width, height, poc),
            closed: Mutex::new(false),
            changed: Condvar::new(),
        }
    }

    /// Waits until `ready`, which stays true once it is: an error if that will never be.
    fn wait(&self, place: Option<&Place>, ready: impl Fn() -> bool) -> Result<(), Error> {
        if ready() {
            return Ok(());
        }
        let Some(place) = place else {
            return self.sleep(ready);
        };
        place.places.give();
        let result = self.sleep(ready);
        place.places.take(place.number);
        result
    }

    #[cold]
    fn sleep(&self, ready: impl Fn() -> bool) -> Result<(), Error> {
        let mut closed = lock(&self.closed);
        while !ready() {
            if *closed {
                return Err(Error::Invalid("the reference picture is damaged"));
            }
            let waited = self.changed.wait(closed);
            closed = waited.unwrap_or_else(PoisonError::into_inner);
        }
        Ok(())
    }

    /// Tells the threads that wait to look again.
    fn notify(&self) {
        drop(lock(&self.closed));
        self.changed.notify_all();
    }

    /// Waits for the lines of luma up to `last`, and those of chroma that go with them.
    #[inline]
    pub(crate) fn wait_for_line(&self, last: u32, place: Option<&Place>) -> Result<(), Error> {
        let at = ((last + LATE) / BAND) as usize;
        self.wait(place, || match &self.bands {
            AllBands::Narrow(bands) => is_there(bands, at),
            AllBands::Wide(bands) => is_there(bands, at),
        })
    }

    /// Waits for the motion of the first `end` lines of luma.
    pub(crate) fn wait_for_motion(&self, end: u32, place: Option<&Place>) -> Result<(), Error> {
        self.wait(place, || self.motion.is_known(end))
    }

    pub(crate) fn bands(&self) -> &AllBands {
        &self.bands
    }

    /// Whether all its lines are there.
    pub(crate) fn is_whole(&self) -> bool {
        match &self.bands {
            AllBands::Narrow(bands) => bands.iter().all(|band| band.get().is_some()),
            AllBands::Wide(bands) => bands.iter().all(|band| band.get().is_some()),
        }
    }

    /// The picture at its coded size, once it [is whole](Self::is_whole).
    pub(crate) fn to_decoded(&self) -> DecodedFrame {
        let Spare { narrow, wide } = &*self.spare;
        let all = wide.format.full_window();
        match &self.bands {
            AllBands::Narrow(bands) => {
                let mut frame = emptied(&narrow.whole, &narrow.format);
                self.samples(bands, all, &mut frame.planes);
                DecodedFrame::U8(frame)
            }
            AllBands::Wide(bands) => {
                let mut frame = emptied(&wide.whole, &wide.format);
                self.samples(bands, all, &mut frame.planes);
                DecodedFrame::U16(frame)
            }
        }
    }

    /// The part `crop` in 16-bit samples, once the picture [is whole](Self::is_whole).
    pub(crate) fn to_frame(&self, crop: CropWindow) -> Frame {
        let mut frame = self.spare.format().clone();
        (frame.widths, frame.heights) = (crop.widths, crop.heights);
        match &self.bands {
            AllBands::Narrow(bands) => self.samples(bands, crop, &mut frame.planes),
            AllBands::Wide(bands) => self.samples(bands, crop, &mut frame.planes),
        }
        frame
    }

    /// Adds the samples of its `bands` inside `crop` to empty `planes`.
    fn samples<F: ReconFrame, U: From<F::Sample>>(
        &self,
        bands: &BandsOf<F>,
        crop: CropWindow,
        planes: &mut [Vec<U>; 3],
    ) {
        for (c, plane) in planes.iter_mut().enumerate() {
            let [x, y, width, height] =
                [crop.x[c], crop.y[c], crop.widths[c], crop.heights[c]].map(|v| v as usize);
            let (lines, stride) = (self.plane(bands, c), self.spare.format().widths[c] as usize);
            plane.reserve_exact(width * height);
            for y in (y..y + height).filter(|_| width > 0) {
                let line = &lines.line(y, stride)[x..x + width];
                plane.extend(line.iter().map(|&v| U::from(v)));
            }
        }
    }

    /// The band to convert the row `row` of the part `crop` from: a view that starts with a row before,
    /// which it, and the row after the last to convert from there: colours between two lines of chroma
    /// need both. Once the picture [is whole](Self::is_whole).
    pub(crate) fn view_at(&self, row: u32, crop: CropWindow) -> (DecodedFrameView<'_>, u32, u32) {
        const MIDDLE: u32 = LATE + MORE / 2;
        let last = (self.spare.format().heights[0] + LATE).div_ceil(BAND) - 1;
        let at = ((row + crop.y[0] + MIDDLE) / BAND).min(last);
        let line = |c: usize| (at * self.band[c]).saturating_sub(self.late[c] + self.more[c]);
        let first = line(0).saturating_sub(crop.y[0]);
        let mut part = crop;
        for c in (0..3).filter(|&c| crop.widths[c] > 0) {
            let before = first / (BAND / self.band[c]);
            part.y[c] = crop.y[c] + before - line(c);
            part.heights[c] -= before;
        }
        let end = if at == last {
            crop.heights[0]
        } else {
            ((at + 1) * BAND - MIDDLE - crop.y[0]).min(crop.heights[0])
        };
        let view = match &self.bands {
            AllBands::Narrow(bands) => bands[at as usize].get().map(|band| band.view(part)),
            AllBands::Wide(bands) => bands[at as usize].get().map(|band| band.view(part)),
        };
        (view.expect("a whole picture"), first, end)
    }

    /// Component `c` of its `bands`.
    pub(crate) fn plane<'a, F>(&self, bands: &'a BandsOf<F>, c: usize) -> Bands<'a, F> {
        Bands {
            bands,
            log2_lines: self.band[c].ilog2(),
            late: self.late[c] as usize,
            more: self.more[c] as usize,
            c,
        }
    }
}

impl Drop for RowsPicture {
    fn drop(&mut self) {
        match &mut self.bands {
            AllBands::Narrow(bands) => {
                let bands = bands.drain(..).filter_map(OnceLock::into_inner);
                lock(&self.spare.narrow.bands).extend(bands);
            }
            AllBands::Wide(bands) => {
                let bands = bands.drain(..).filter_map(OnceLock::into_inner);
                lock(&self.spare.wide.bands).extend(bands);
            }
        }
    }
}

/// A component of a [`RowsPicture`], whose lines read are there.
#[derive(Clone, Copy)]
pub(crate) struct Bands<'a, F> {
    bands: &'a [OnceLock<F>],
    /// Its logarithm: each block would take many divisions.
    log2_lines: u32,
    late: usize,
    more: usize,
    c: usize,
}

impl<F: ReconFrame> Bands<'_, F> {
    /// The band of line `y`, and the first line there.
    #[inline]
    fn place(&self, y: usize) -> (&[F::Sample], usize) {
        let at = (y + self.late) >> self.log2_lines;
        // The first band starts with the picture.
        let first = (at << self.log2_lines).saturating_sub(self.late + self.more);
        (self.band(at), first)
    }

    #[inline]
    fn band(&self, at: usize) -> &[F::Sample] {
        let band = self.bands.get(at).and_then(OnceLock::get);
        band.map_or(&[], |lines| lines.plane(self.c))
    }
}

impl<F: ReconFrame> Lines<F::Sample> for Bands<'_, F> {
    #[inline]
    fn from(&self, y: usize, count: usize, stride: usize) -> (&[F::Sample], usize) {
        // The last band that has line `y`, if the others do not all come before.
        let last = (y + count - 1 + self.late) >> self.log2_lines;
        let at = last.min((y + self.late + self.more) >> self.log2_lines);
        let first = (at << self.log2_lines).saturating_sub(self.late + self.more);
        let lines = (((at + 1) << self.log2_lines) - self.late - y).min(count);
        (&self.band(at)[(y - first) * stride..], lines)
    }

    #[inline]
    fn line(&self, y: usize, stride: usize) -> &[F::Sample] {
        let (band, first) = self.place(y);
        &band[(y - first) * stride..][..stride]
    }
}

/// Gives the lines of a picture being decoded to those that refer to it. No more come once it is
/// dropped.
#[derive(Debug)]
pub(crate) struct Publisher<'a> {
    pub(crate) picture: &'a RowsPicture,
    pub(crate) place: &'a Place,
    bands: usize,
    motion: usize,
}

impl<'a> Publisher<'a> {
    pub(crate) fn new(picture: &'a RowsPicture, place: &'a Place) -> Self {
        Self {
            picture,
            place,
            bands: 0,
            motion: 0,
        }
    }

    /// The motion of the first `end` lines of luma is known.
    pub(crate) fn motion(&mut self, end: u32, info: &FilterInfo) {
        self.motion = (self.picture.motion).add_lines(self.motion, end, info);
        self.picture.notify();
    }

    /// The first `lines` of each plane are finished. `planes` start with line `kept` of each.
    pub(crate) fn lines<T: PlaneSample>(
        &mut self,
        planes: &[Vec<T>; 3],
        kept: [usize; 3],
        lines: [u32; 3],
    ) {
        let (picture, first) = (self.picture, self.bands);
        let Spare { narrow, wide } = &*picture.spare;
        let format = &wide.format;
        // The samples of plane `c` in band `at`, if they are finished.
        let samples = |at: usize, c: usize| {
            let (at, lines_of, late) = (at as u32, picture.band[c], picture.late[c]);
            let end = ((at + 1) * lines_of - late).min(format.heights[c]);
            let start = (at * lines_of).saturating_sub(late + picture.more[c]);
            (lines[c] >= end).then(|| {
                let line = |y: u32| (y as usize - kept[c]) * format.widths[c] as usize;
                &planes[c][line(start.min(end))..line(end)]
            })
        };
        let all = |at: usize| Some([samples(at, 0)?, samples(at, 1)?, samples(at, 2)?]);
        let size = |c: usize| (format.widths[c] * (picture.band[c] + picture.more[c])) as usize;
        self.bands = match &picture.bands {
            AllBands::Narrow(bands) => copy_bands(bands, first, |at| {
                let (lines, mut band) = (all(at)?, emptied(&narrow.bands, &narrow.format));
                for (c, plane) in band.planes.iter_mut().enumerate() {
                    plane.reserve_exact(size(c));
                    plane.extend(lines[c].iter().map(|v| v.to_i32() as u8));
                }
                Some(band)
            }),
            AllBands::Wide(bands) => copy_bands(bands, first, |at| {
                let (lines, mut band) = (all(at)?, emptied(&wide.bands, &wide.format));
                for (c, plane) in band.planes.iter_mut().enumerate() {
                    plane.reserve_exact(size(c));
                    plane.extend(lines[c].iter().map(|v| v.to_i32() as u16));
                }
                Some(band)
            }),
        };
        if self.bands > first {
            picture.notify();
        }
    }

    /// The first line of each plane that [`lines`](Self::lines) still needs.
    pub(crate) fn first_lines(&self) -> [u32; 3] {
        let (picture, at) = (self.picture, self.bands as u32);
        [0, 1, 2].map(|c| (at * picture.band[c]).saturating_sub(picture.late[c] + picture.more[c]))
    }
}

impl Drop for Publisher<'_> {
    fn drop(&mut self) {
        *lock(&self.picture.closed) = true;
        self.picture.changed.notify_all();
    }
}

type Task<S, R> = (Work<S, R>, Arc<Outcome<R>>);
type Work<S, R> = Box<dyn FnOnce(&mut S) -> R + Send>;
type Caught<R> = Result<R, Box<dyn Any + Send>>;

/// The threads that run the work of a queue, first come, first served. They end with it.
pub(crate) struct Workers<S, R> {
    queue: Arc<Mutex<Queue<S, R>>>,
}

struct Queue<S, R> {
    tasks: VecDeque<Task<S, R>>,
    threads: usize,
}

/// What some work returned, once it did.
pub(crate) struct Outcome<R> {
    result: Mutex<Option<Caught<R>>>,
    done: Condvar,
}

impl<R> Outcome<R> {
    /// Waits for the end of the work, and panics if it did.
    pub(crate) fn wait(&self) -> R {
        let mut result = lock(&self.result);
        loop {
            match result.take() {
                Some(Ok(value)) => return value,
                Some(Err(panic)) => resume_unwind(panic),
                None => {}
            }
            let waited = self.done.wait(result);
            result = waited.unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl<S, R> Default for Workers<S, R> {
    fn default() -> Self {
        Self {
            queue: Arc::new(Mutex::new(Queue {
                tasks: VecDeque::new(),
                threads: 0,
            })),
        }
    }
}

impl<S: Default + 'static, R: Send + 'static> Workers<S, R> {
    /// Runs `work` on one of `threads` threads, with what the work before it on that thread left.
    /// `None` if there is no thread.
    pub(crate) fn run(&self, threads: usize, work: Work<S, R>) -> Option<Arc<Outcome<R>>> {
        let outcome = Arc::new(Outcome {
            result: Mutex::new(None),
            done: Condvar::new(),
        });
        let mut queue = lock(&self.queue);
        queue.tasks.push_back((work, Arc::clone(&outcome)));
        if queue.threads < threads {
            let shared = Arc::clone(&self.queue);
            let thread = std::thread::Builder::new().spawn(move || {
                let mut state = S::default();
                loop {
                    let mut queue = lock(&shared);
                    let Some((work, outcome)) = queue.tasks.pop_front() else {
                        queue.threads -= 1;
                        break;
                    };
                    drop(queue);
                    let result = catch_unwind(AssertUnwindSafe(|| work(&mut state)));
                    *lock(&outcome.result) = Some(result);
                    outcome.done.notify_all();
                }
            });
            if thread.is_ok() {
                queue.threads += 1;
            } else if queue.threads == 0 {
                queue.tasks.pop_back();
                return None;
            }
        }
        Some(outcome)
    }

    /// Forgets the work that has not begun.
    pub(crate) fn clear(&self) {
        lock(&self.queue).tasks.clear();
    }
}
