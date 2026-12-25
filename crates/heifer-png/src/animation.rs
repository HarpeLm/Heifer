//! Frames of animated files.

use std::borrow::Cow;
use std::marker::PhantomData;
use std::time::Duration;

use crate::chunks::{Chunks, Joined, Parts};
use crate::decode::Png;
use crate::expand::to_u8;
use crate::{AnimationInfo, Error, Frame, FrameInfo, Image, Options, Sample};

/// The frames of an animated PNG file, decoded and composed one after the other.
///
/// It stops after a frame that cannot be decoded, whose error it gives.
pub struct Animation<'a, S = u8> {
    data: Cow<'a, [u8]>,
    /// Bytes of `data` after the last chunk that was read.
    rest: usize,
    png: Png<'static>,
    info: AnimationInfo,
    options: Options,
    /// Frames that are left.
    left: u32,
    /// The number that the next chunk of the animation must have.
    sequence: u32,
    canvas: Canvas,
    sample: PhantomData<S>,
}

/// The frames shown so far, with the precision of the file.
enum Canvas {
    Eight(Layers<u8>),
    Sixteen(Layers<u16>),
}

impl<'a, S: Sample> Animation<'a, S> {
    /// Opens a file, borrowed or not, or gives `None` if it is a PNG file without animation.
    pub fn new(data: impl Into<Cow<'a, [u8]>>, options: &Options) -> Result<Option<Self>, Error> {
        let data = data.into();
        let png = Png::new(&data)?;
        let Some(info) = png.animation else {
            return Ok(None);
        };
        png.check_limits::<S>(4, layers_memory(&png), options)?;
        Ok(Some(Self {
            rest: png.chunks.length(),
            info,
            options: *options,
            left: info.frames,
            sequence: 0,
            canvas: if png.format.depth == 16 {
                Canvas::Sixteen(Layers::new())
            } else {
                Canvas::Eight(Layers::new())
            },
            png: png.detach(),
            data,
            sample: PhantomData,
        }))
    }

    /// The number of frames, and how many times to play them.
    pub fn info(&self) -> AnimationInfo {
        self.info
    }

    fn next_frame(&mut self) -> Result<Frame<S>, Error> {
        let mut chunks = Chunks::last(&self.data, self.rest);
        let (control, parts) = next_data(&self.png, &mut chunks, &mut self.sequence)?;
        self.rest = chunks.length();
        let more = layers_memory(&self.png).saturating_add(parts.memory());
        self.png.check_limits::<S>(4, more, &self.options)?;
        let joined = parts.join();
        let (data, transparent) = match &mut self.canvas {
            Canvas::Eight(layers) => layers.compose(&self.png, &control, &joined)?,
            Canvas::Sixteen(layers) => layers.compose(&self.png, &control, &joined)?,
        };
        Ok(Frame {
            image: Image::new(
                self.png.width,
                self.png.height,
                S::depth(self.png.format.depth.max(8)),
                transparent,
                data,
            ),
            delay: control.delay,
        })
    }
}

/// Finds the next frame.
fn next_data<'a>(
    png: &Png<'_>,
    chunks: &mut Chunks<'a>,
    sequence: &mut u32,
) -> Result<(Control, Parts<'a>), Error> {
    let mut control = None;
    loop {
        let start = chunks.clone();
        let chunk = chunks.next().ok_or(Error::UnexpectedEof)?;
        match (&chunk.name, control.take()) {
            (b"fcTL", None) => {
                chunk.check()?;
                let data = next_in_sequence(chunk.data, sequence)?;
                let read = Control::read(data).filter(|control| control.fits(png));
                control = Some(read.ok_or(Error::Corrupt("frame control"))?);
            }
            (b"IDAT", Some(control)) => {
                if !control.covers(png) {
                    return Err(Error::Corrupt("frame control"));
                }
                *chunks = start;
                return Ok((control, chunks.parts(b"IDAT", Ok)?));
            }
            (b"fdAT", Some(control)) => {
                *chunks = start;
                let part = |data| next_in_sequence(data, sequence);
                return Ok((control, chunks.parts(b"fdAT", part)?));
            }
            (b"fcTL" | b"fdAT", _) => return Err(Error::Corrupt("order of the frames")),
            (b"IEND", _) => return Err(Error::Corrupt("fewer frames than announced")),
            (b"IDAT" | b"PLTE", before) => control = before,
            (_, before) if chunk.is_ancillary() => control = before,
            _ => return Err(Error::Corrupt("unknown critical chunk")),
        }
    }
}

pub(crate) fn read_frames(data: &[u8]) -> Result<Vec<FrameInfo>, Error> {
    let png = Png::new(data)?;
    let mut chunks = png.chunks.clone();
    let mut sequence = 0;
    let count = png.animation.map_or(0, |animation| animation.frames);
    (0..count)
        .map(|index| {
            let (control, _) = next_data(&png, &mut chunks, &mut sequence)?;
            let hides = control.covers(&png) && !(control.over && png.format.has_alpha);
            Ok(FrameInfo {
                delay: control.delay,
                keyframe: index == 0 || hides,
            })
        })
        .collect()
}

impl<S: Sample> Iterator for Animation<'_, S> {
    type Item = Result<Frame<S>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.left = self.left.checked_sub(1)?;
        let frame = self.next_frame();
        if frame.is_err() {
            self.left = 0;
        }
        Some(frame)
    }
}

/// The memory of the canvas and of a frame to put on it, or of what a frame hides.
fn layers_memory(png: &Png<'_>) -> u64 {
    let pixel = if png.format.depth == 16 { 8 } else { 4 };
    (u64::from(png.width) * u64::from(png.height)).saturating_mul(3 * pixel)
}

/// Checks the number that starts a chunk of an animation, and gives what follows.
fn next_in_sequence<'a>(data: &'a [u8], sequence: &mut u32) -> Result<&'a [u8], Error> {
    let (number, rest) = data
        .split_first_chunk::<4>()
        .ok_or(Error::Corrupt("frame"))?;
    if u32::from_be_bytes(*number) != *sequence {
        return Err(Error::Corrupt("order of the frames"));
    }
    *sequence = sequence.wrapping_add(1);
    Ok(rest)
}

/// What becomes of a frame before the next one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Disposal {
    Keep,
    Clear,
    Restore,
}

/// An `fcTL` chunk.
#[derive(Clone, Copy)]
struct Control {
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    delay: Duration,
    disposal: Disposal,
    /// Whether the frame is blended with what is under it.
    over: bool,
}

impl Control {
    /// Reads the chunk without its sequence number.
    fn read(data: &[u8]) -> Option<Self> {
        let (numbers, rest) = data.split_first_chunk::<16>()?;
        let [width, height, x, y] =
            std::array::from_fn(|index| u32::from_be_bytes(numbers.as_chunks::<4>().0[index]));
        let &[a, b, c, d, disposal, over @ (0 | 1)] = rest else {
            return None;
        };
        let seconds = u64::from(u16::from_be_bytes([a, b]));
        let parts = match u16::from_be_bytes([c, d]) {
            0 => 100,
            parts => u64::from(parts),
        };
        Some(Self {
            width,
            height,
            x,
            y,
            delay: Duration::from_nanos((seconds * 1_000_000_000 + parts / 2) / parts),
            disposal: match disposal {
                0 => Disposal::Keep,
                1 => Disposal::Clear,
                2 => Disposal::Restore,
                _ => return None,
            },
            over: over == 1,
        })
    }

    /// Whether the frame has pixels, all in the image.
    fn fits(&self, png: &Png<'_>) -> bool {
        let inside = |start: u32, size: u32, whole: u32| {
            size > 0 && start.checked_add(size).is_some_and(|end| end <= whole)
        };
        inside(self.x, self.width, png.width) && inside(self.y, self.height, png.height)
    }

    fn covers(&self, png: &Png<'_>) -> bool {
        (self.width, self.height) == (png.width, png.height)
    }

    /// The rows of the frame in `canvas`, whose rows have `stride` pixels.
    fn rows<'c, T>(
        &self,
        canvas: &'c mut [[T; 4]],
        stride: usize,
    ) -> impl Iterator<Item = &'c mut [[T; 4]]> {
        let (x, width) = (self.x as usize, self.width as usize);
        canvas
            .chunks_exact_mut(stride)
            .skip(self.y as usize)
            .take(self.height as usize)
            .map(move |row| &mut row[x..x + width])
    }
}

struct Layers<T> {
    /// The pixels shown, or nothing before the first frame.
    canvas: Vec<T>,
    /// The last frame, and what it hides if it must be restored.
    last: Option<(Control, Vec<[T; 4]>)>,
    /// Whether the canvas may show transparent pixels of its own.
    holes: bool,
}

impl<T: Sample> Layers<T> {
    fn new() -> Self {
        Self {
            canvas: Vec::new(),
            last: None,
            holes: false,
        }
    }

    /// Puts a frame on the canvas, and gives a copy of it, and whether it may be transparent.
    fn compose<S: Sample>(
        &mut self,
        png: &Png<'_>,
        control: &Control,
        joined: &Joined<'_>,
    ) -> Result<(Vec<S>, bool), Error> {
        let frame: Vec<T> = png.pixels(control.width, control.height, joined, 4)?;
        let frame = frame
            .as_chunks::<4>()
            .0
            .chunks_exact(control.width as usize);
        let stride = png.width as usize;
        let first = self.canvas.is_empty();
        if first {
            self.canvas = vec![T::default(); stride * png.height as usize * 4];
            self.holes = !control.covers(png);
        }
        let canvas = self.canvas.as_chunks_mut::<4>().0;

        if let Some((last, hidden)) = self.last.take() {
            match last.disposal {
                Disposal::Keep => {}
                Disposal::Clear => {
                    last.rows(canvas, stride)
                        .for_each(|row| row.fill([T::default(); 4]));
                    self.holes = true;
                }
                Disposal::Restore => {
                    let hidden = hidden.chunks_exact(last.width as usize);
                    for (row, hidden) in last.rows(canvas, stride).zip(hidden) {
                        row.copy_from_slice(hidden);
                    }
                }
            }
        }
        let mut hidden = Vec::new();
        if control.disposal == Disposal::Restore {
            for row in control.rows(canvas, stride) {
                hidden.extend_from_slice(row);
            }
            // Nothing but transparent pixels is under the first frame.
            self.holes |= first;
        }
        for (row, frame) in control.rows(canvas, stride).zip(frame) {
            if control.over && png.format.has_alpha {
                for (below, above) in row.iter_mut().zip(frame) {
                    *below = over(*below, *above);
                }
            } else {
                row.copy_from_slice(frame);
            }
        }
        self.last = Some((*control, hidden));
        let transparent = self.holes || png.format.has_alpha;
        Ok((convert(&self.canvas), transparent))
    }
}

/// Blends two colours of straight alpha, with rounded results.
fn over<T: Sample>(below: [T; 4], above: [T; 4]) -> [T; 4] {
    let highest = (1u64 << T::depth(16)) - 1;
    let alpha = u64::from(above[3].to_u16());
    if alpha == highest {
        return above;
    }
    if alpha == 0 {
        return below;
    }
    // Weights of both colours, whose sum is the alpha of the result times `highest`.
    let front = alpha * highest;
    let back = u64::from(below[3].to_u16()) * (highest - alpha);
    let sum = front + back;
    std::array::from_fn(|index| {
        let value = if index == 3 {
            (sum + highest / 2) / highest
        } else {
            let [above, below] = [above, below].map(|colour| u64::from(colour[index].to_u16()));
            (above * front + below * back + sum / 2) / sum
        };
        T::from_u16(value as u16)
    })
}

/// Converts samples of a type to another one of at least 8 bits.
fn convert<T: Sample, S: Sample>(samples: &[T]) -> Vec<S> {
    let shorter = T::depth(16) > S::depth(16);
    samples
        .iter()
        .map(|sample| {
            let value = sample.to_u16();
            S::from_u16(if shorter { to_u8(value).into() } else { value })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunks::tests::file;
    use crate::decode::tests::{header, zlib};

    const CLEAR: u8 = 1;
    const RESTORE: u8 = 2;

    /// A frame control chunk without its number: the area, the delay, the disposal and the blend.
    fn control(area: [u32; 4], delay: [u16; 2], disposal: u8, over: u8) -> Vec<u8> {
        let mut data = area.map(u32::to_be_bytes).concat();
        data.extend(delay.map(u16::to_be_bytes).concat());
        data.extend([disposal, over]);
        data
    }

    /// A gray and alpha animation of 2x1 pixels: the still image, if it is not a frame, then the
    /// control chunks and the filtered data of the frames.
    fn animation(still: Option<&[u8]>, frames: &[(Vec<u8>, &[u8])], number: u32) -> Vec<u8> {
        let mut chunks: Vec<([u8; 4], Vec<u8>)> = vec![
            (*b"IHDR", header(2, 1, 8, 4, 0)),
            (*b"acTL", [number.to_be_bytes(), [0, 0, 0, 7]].concat()),
        ];
        chunks.extend(still.map(|data| (*b"IDAT", zlib(data))));
        let mut sequence = 0u32;
        let mut numbered = |data: &[u8]| {
            sequence += 1;
            [&(sequence - 1).to_be_bytes(), data].concat()
        };
        for (index, (control, data)) in frames.iter().enumerate() {
            chunks.push((*b"fcTL", numbered(control)));
            chunks.push((*b"tEXt", Vec::new()));
            let data = zlib(data);
            if index == 0 && still.is_none() {
                chunks.push((*b"IDAT", data));
            } else {
                for part in data.chunks(5) {
                    chunks.push((*b"fdAT", numbered(part)));
                }
            }
        }
        chunks.push((*b"IEND", Vec::new()));
        let chunks: Vec<_> = chunks.iter().map(|(n, data)| (n, &data[..])).collect();
        file(&chunks)
    }

    /// The gray and alpha samples of the frames, and what stops them.
    fn play(file: &[u8]) -> (Vec<[u8; 4]>, Option<Error>) {
        let mut frames = Vec::new();
        for frame in Animation::<u8>::new(file, &Options::default())
            .unwrap()
            .unwrap()
        {
            match frame {
                Ok(frame) => {
                    let data = frame.image.data;
                    frames.push([data[0], data[3], data[4], data[7]]);
                }
                Err(error) => return (frames, Some(error)),
            }
        }
        (frames, None)
    }

    #[test]
    fn frames_are_composed() {
        let all = [2, 1, 0, 0];
        let right = [1, 1, 1, 0];
        let frames = [
            (control(all, [1, 4], 0, 0), &[0, 10, 255, 20, 100][..]),
            (control(right, [1, 0], RESTORE, 1), &[0, 200, 128]),
            (control(right, [0, 9], CLEAR, 0), &[0, 7, 0]),
            (control([1, 1, 0, 0], [2, 1], 0, 1), &[0, 9, 0]),
        ];
        let file = animation(None, &frames, 4);
        let (composed, error) = play(&file);
        assert_eq!(error, None);
        // 128 + 100 * 127 / 255 = 177.8, and (200 * 128 + 20 * 49.8) / 177.8 = 149.58.
        assert_eq!(
            composed,
            [
                [10, 255, 20, 100],
                [10, 255, 150, 178],
                [10, 255, 7, 0],
                [10, 255, 0, 0]
            ]
        );
        let mut animation = Animation::<u16>::new(&file, &Options::default())
            .unwrap()
            .unwrap();
        assert_eq!(animation.info().plays, 7);
        assert_eq!(
            crate::read_info(&file).unwrap().animation,
            Some(animation.info())
        );
        let delays: Vec<u128> = animation
            .by_ref()
            .map(|frame| frame.unwrap().delay.as_millis())
            .collect();
        assert_eq!(delays, [250, 10, 0, 2000]);
        assert!(animation.next().is_none());
        let read = crate::read_frames(&file).unwrap();
        let read: Vec<_> = read
            .iter()
            .map(|frame| (frame.delay.as_millis(), frame.keyframe))
            .collect();
        assert_eq!(read, [(250, true), (10, false), (0, false), (2000, false)]);

        // The still image is not a frame, and what the first frame leaves out is transparent.
        let still = super::tests::animation(Some(&[0, 1, 2, 3, 4]), &frames[1..], 3);
        let (composed, error) = play(&still);
        assert_eq!(error, None);
        assert_eq!(composed, [[0, 0, 200, 128], [0, 0, 7, 0], [0; 4]]);
        assert_eq!(crate::decode(&still).unwrap().data[..4], [1, 1, 1, 2]);
    }

    #[test]
    fn blending_is_rounded() {
        for (above, below, expected) in [
            ([9, 8, 7, 255], [1, 1, 1, 9], [9, 8, 7, 255]),
            ([9, 8, 7, 0], [1, 1, 1, 9], [1, 1, 1, 9]),
            ([9, 8, 7, 1], [0, 0, 0, 0], [9, 8, 7, 1]),
            ([255, 0, 100, 128], [0, 255, 100, 255], [128, 127, 100, 255]),
        ] {
            assert_eq!(over::<u8>(below, above), expected);
        }
        let wide = over::<u16>([0, 65535, 0, 65535], [65535, 65535, 0, 32768]);
        assert_eq!(wide, [32768, 65535, 0, 65535]);
    }

    #[test]
    fn invalid_animations_leave_the_still_image() {
        let all = [2, 1, 0, 0];
        let data = &[0, 1, 2, 3, 4][..];
        let good = (control(all, [1, 1], 0, 0), data);
        let damaged = Error::Corrupt("image data");
        for (file, count, error) in [
            (
                animation(None, std::slice::from_ref(&good), 2),
                1,
                Error::Corrupt("fewer frames than announced"),
            ),
            (
                animation(None, &[good.clone(), (good.0.clone(), &data[..4])], 2),
                1,
                damaged,
            ),
            (
                animation(Some(data), &[(good.0.clone(), &[9; 5])], 1),
                0,
                Error::Corrupt("filter"),
            ),
        ] {
            assert_eq!(play(&file).0.len(), count);
            assert_eq!(play(&file).1, Some(error));
            assert_eq!(crate::decode(&file).unwrap().data[4..], [3, 3, 3, 4]);
        }
        let wrong = Some(Error::Corrupt("frame control"));
        for bad in [
            control([1, 1, 0, 0], [1, 1], 0, 0),
            control([2, 1, 1, 0], [1, 1], 0, 0),
            control([2, 1, u32::MAX, 0], [1, 1], 0, 0),
            control([0, 1, 0, 0], [1, 1], 0, 0),
            control(all, [1, 1], 3, 0),
            control(all, [1, 1], 0, 2),
            vec![0; 3],
        ] {
            assert_eq!(play(&animation(None, &[(bad, data)], 1)).1, wrong);
        }
        // A file cut short, a wrong checksum and a wrong number stop the animation.
        let file = animation(None, &[good.clone(), good], 2);
        assert_eq!(play(&file).0.len(), 2);
        let second = file.windows(4).rposition(|name| name == b"fcTL").unwrap();
        assert_eq!(
            play(&file[..second + 60]),
            (vec![[1, 2, 3, 4]], Some(Error::UnexpectedEof))
        );
        let mut bad = file.clone();
        bad[second + 7] = 5;
        assert_eq!(
            play(&bad),
            (vec![[1, 2, 3, 4]], Some(Error::Checksum(*b"fcTL")))
        );
        let sum = crate::crc::crc32(&[&bad[second..second + 30]]);
        bad[second + 30..second + 34].copy_from_slice(&sum.to_be_bytes());
        assert_eq!(play(&bad).1, Some(Error::Corrupt("order of the frames")));
        assert!(crate::decode(&bad).is_ok());

        for number in [0, 1 << 31] {
            let file = animation(Some(data), &[], number);
            let options = Options::default();
            assert!(Animation::<u8>::new(&file, &options).unwrap().is_none());
            assert_eq!(crate::read_info(&file).unwrap().animation, None);
        }
    }

    #[test]
    fn animations_have_limits() {
        let file = animation(Some(&[0; 5]), &[], u32::MAX >> 1);
        // Three times the canvas, the frame to give and a row more, of 8 bytes, the data and two
        // rows.
        let mut options = Options {
            max_alloc: 5 * 8 + 5 + 8,
            ..Options::default()
        };
        assert!(Animation::<u8>::new(&file, &options).is_ok());
        options.max_alloc -= 1;
        assert!(matches!(
            Animation::<u8>::new(&file, &options),
            Err(Error::Limits)
        ));
    }
}
