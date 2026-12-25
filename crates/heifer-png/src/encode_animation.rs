//! Encoding of animations: only what changes from one frame to the next is written.

use std::time::Duration;

use crate::encode::{PART_BYTES, SIGNATURE, check, image_source, write_header, write_pixels};
use crate::filter::filter;
use crate::parallel::{for_each, threads};
use crate::reduce::{Format, Reduced, Source, scale, smallest_format};
use crate::write_metadata::{MAX_INTEGER, allowed_colours, chunk};
use crate::{ColorType, EncodeOptions, Error, Frame, Sample, Speed};

/// A part of the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Area {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

impl Area {
    fn pixels(self) -> usize {
        self.width * self.height
    }
}

/// What is on the screen before a frame: an earlier one, of which an area may have been cleared.
#[derive(Clone, Copy)]
struct Canvas {
    frame: usize,
    cleared: Option<Area>,
}

/// What becomes of a frame before the next one, by its number in the file.
#[derive(Clone, Copy)]
enum Disposal {
    Keep = 0,
    Clear = 1,
    Restore = 2,
}

/// How a frame is written.
#[derive(Clone, Copy)]
struct Step {
    canvas: Canvas,
    area: Area,
    disposal: Disposal,
    /// Whether the frame is blended over the canvas, with transparent pixels where nothing
    /// changes.
    over: bool,
    /// The number of its first chunk.
    sequence: u32,
}

/// Encodes frames of the same size and depth as an animated PNG file, whose first frame is the
/// image that viewers without support for animations show.
///
/// Delays are at most 65,535 seconds. Those that are not whole milliseconds take the closest
/// fraction of 16-bit numbers. The frames come back with an alpha channel even if they are opaque,
/// when transparent pixels stand for those that do not change.
pub fn encode_animation<S: Sample>(
    frames: &[Frame<S>],
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    let Some(first) = frames.first() else {
        return Err(Error::InvalidInput("an animation without frames"));
    };
    if options.plays > MAX_INTEGER {
        return Err(Error::InvalidInput("more than 2^31 - 1 plays"));
    }
    let size = |frame: &Frame<S>| (frame.image.width, frame.image.height, frame.image.bit_depth);
    if frames.iter().any(|frame| size(frame) != size(first)) {
        return Err(Error::InvalidInput("frames of different sizes or depths"));
    }
    let delays: Vec<_> = frames
        .iter()
        .map(|frame| fraction(frame.delay))
        .collect::<Result<_, _>>()?;
    let sources: Vec<_> = frames
        .iter()
        .map(|frame| image_source(&frame.image))
        .collect::<Result<_, _>>()?;
    sources.iter().try_for_each(check)?;
    let Source { width, height, .. } = sources[0];

    let search = options.speed != Speed::Fastest;
    let allowed = allowed_colours(&options.metadata)?;
    let (mut format, _) = smallest_format(&sources, allowed, search, options.max_threads)?;
    let animation = Animation {
        frames: &sources,
        opaque: S::from_u16(first.image.max_value()),
    };
    let mut steps = animation.steps();
    if format.depth < 8 && steps.iter().any(|step| step.area.width < width) {
        // FFmpeg reads smaller samples as if every frame had the width of the image.
        if format.color == ColorType::Gray {
            let scale = 255 / ((1 << format.depth) - 1);
            format.key = format.key.map(|key| key.map(|value| value * scale));
        }
        format.depth = 8;
    }
    let pixels: usize = steps.iter().map(|step| step.area.pixels()).sum();
    let count = threads(options.max_threads, steps.len(), pixels);
    for_each(
        count,
        steps.iter_mut().enumerate().skip(1),
        || (),
        |(), (index, step)| {
            // FFmpeg shows holes in a frame that is blended, then cleared.
            if !matches!(step.disposal, Disposal::Clear) {
                let [plain, blended] = animation.costs(index, step);
                step.over = blended < plain;
            }
            Ok(())
        },
    )?;
    let mut clear = None;
    if steps.iter().any(|step| step.over) {
        clear = animation.transparent(&steps, &mut format);
        for step in &mut steps {
            step.over &= clear.is_some();
        }
    }
    number(&mut steps, &format)?;

    // The frames share the threads, then the parts of each one share what is left.
    let inner_threads = threads(options.max_threads, usize::MAX, pixels) / count;
    let encode = |index: usize, step: &Step, over: bool| -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        let area = step.area;
        let sides =
            [area.width, area.height, area.x, area.y].map(|side| (side as u32).to_be_bytes());
        let delay = delays[index].map(u16::to_be_bytes);
        let parts: [&[u8]; 4] = [
            &step.sequence.to_be_bytes(),
            sides.as_flattened(),
            delay.as_flattened(),
            &[step.disposal as u8, over.into()],
        ];
        chunk(&mut out, b"fcTL", &parts)?;
        let data = animation.pixels(index, step, clear.filter(|_| over));
        let source = Source {
            width: area.width,
            height: area.height,
            alpha: true,
            data: data.as_flattened(),
            ..sources[index]
        };
        let image = Reduced::with_format(source, format.clone())?;
        let filtered = filter(&image, options.speed, inner_threads)?;
        let sequence = (index > 0).then_some(step.sequence + 1);
        write_pixels(&mut out, &filtered, options.speed, inner_threads, sequence)?;
        Ok(out)
    };
    let mut out = SIGNATURE.to_vec();
    let (width, height) = (width as u32, height as u32);
    write_header(&mut out, width, height, &format, &options.metadata)?;
    let numbers = [frames.len() as u32, options.plays].map(u32::to_be_bytes);
    chunk(&mut out, b"acTL", &[numbers.as_flattened()])?;
    // A few frames at a time, so that they are not all in memory twice.
    let batch = 4 * count;
    for first in (0..steps.len()).step_by(batch) {
        let last = steps.len().min(first + batch);
        let mut files = vec![Vec::new(); last - first];
        for_each(
            count,
            (first..).zip(&steps[first..last]).zip(&mut files),
            || (),
            |(), ((index, step), file)| {
                *file = encode(index, step, step.over)?;
                if step.over && options.speed == Speed::Slow {
                    let whole = encode(index, step, false)?;
                    if whole.len() < file.len() {
                        *file = whole;
                    }
                }
                Ok(())
            },
        )?;
        for file in files {
            out.extend_from_slice(&file);
        }
    }
    chunk(&mut out, b"IEND", &[])?;
    Ok(out)
}

/// Numbers the chunks of the frames: one for its description, then one for each part of its pixels,
/// but for the first frame, whose pixels are those of the still image.
fn number(steps: &mut [Step], format: &Format) -> Result<(), Error> {
    let mut next = 0u32;
    for (index, step) in steps.iter_mut().enumerate() {
        step.sequence = next;
        let bytes = (format.row_bytes(step.area.width) + 1) * step.area.height;
        let parts = if index == 0 {
            0
        } else {
            bytes.div_ceil(PART_BYTES)
        };
        next = u32::try_from(parts + 1)
            .ok()
            .and_then(|chunks| next.checked_add(chunks))
            .filter(|&next| next <= MAX_INTEGER)
            .ok_or(Error::InvalidInput("too many frames"))?;
    }
    Ok(())
}

struct Animation<'a, S> {
    frames: &'a [Source<'a, S>],
    /// The highest alpha sample.
    opaque: S,
}

impl<S: Sample> Animation<'_, S> {
    /// A row of a frame, copied to `buffer` if it is not in memory as it is shown.
    fn row<'b>(&'b self, frame: usize, y: usize, buffer: &'b mut Vec<[S; 4]>) -> &'b [[S; 4]] {
        let source = &self.frames[frame];
        let row = source.row(y).as_chunks().0;
        if source.alpha {
            return row;
        }
        // Alpha samples that do not count may have any value.
        buffer.clear();
        buffer.extend(row.iter().map(|&[r, g, b, _]| [r, g, b, self.opaque]));
        buffer
    }

    /// A row of what is on the screen before a frame.
    fn canvas_row<'b>(
        &'b self,
        canvas: &Canvas,
        y: usize,
        buffer: &'b mut Vec<[S; 4]>,
    ) -> &'b [[S; 4]] {
        let Some(area) = canvas
            .cleared
            .filter(|area| (area.y..area.y + area.height).contains(&y))
        else {
            return self.row(canvas.frame, y, buffer);
        };
        let mut row = Vec::new();
        let row = self.row(canvas.frame, y, &mut row);
        buffer.clear();
        buffer.extend_from_slice(row);
        buffer[area.x..][..area.width].fill([S::default(); 4]);
        buffer
    }

    /// The smallest area with all the pixels of a frame that are not on the canvas yet. It has at
    /// least one pixel.
    fn changes(&self, canvas: &Canvas, frame: usize) -> Area {
        let Source { width, height, .. } = self.frames[frame];
        let (mut left, mut right, mut top, mut bottom) = (width, 0, height, 0);
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for y in 0..height {
            let before = self.canvas_row(canvas, y, &mut before);
            let after = self.row(frame, y, &mut after);
            if before == after {
                continue;
            }
            let mut pairs = before.iter().zip(after);
            left = left.min(pairs.position(|(a, b)| a != b).unwrap_or(0));
            let mut pairs = before.iter().zip(after);
            right = right.max(pairs.rposition(|(a, b)| a != b).unwrap_or(0) + 1);
            top = top.min(y);
            bottom = y + 1;
        }
        if bottom == 0 {
            (left, right, top, bottom) = (0, 1, 0, 1);
        }
        Area {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }

    /// The area of every frame, and the disposal of the one before that makes it the smallest,
    /// unless that one is better blended than cleared.
    fn steps(&self) -> Vec<Step> {
        let Source { width, height, .. } = self.frames[0];
        let step = |canvas, area| Step {
            canvas,
            area,
            disposal: Disposal::Keep,
            over: false,
            sequence: 0,
        };
        // The canvas of the first frame does not count, as it covers all of it.
        let nothing = Canvas {
            frame: 0,
            cleared: None,
        };
        let whole = Area {
            x: 0,
            y: 0,
            width,
            height,
        };
        let mut steps = Vec::with_capacity(self.frames.len());
        steps.push(step(nothing, whole));
        for frame in 1..self.frames.len() {
            let last = &mut steps[frame - 1];
            let kept = Canvas {
                frame: frame - 1,
                cleared: None,
            };
            let cleared = Canvas {
                cleared: Some(last.area),
                ..kept
            };
            let mut best = (Disposal::Keep, step(kept, self.changes(&kept, frame)));
            let mut not_cleared = best;
            // Nothing comes before the first frame that could be restored.
            let others = [(Disposal::Clear, cleared), (Disposal::Restore, last.canvas)];
            for (disposal, canvas) in others.into_iter().take(if frame == 1 { 1 } else { 2 }) {
                let other = step(canvas, self.changes(&canvas, frame));
                if other.area.pixels() < best.1.area.pixels() {
                    best = (disposal, other);
                }
                if matches!(disposal, Disposal::Restore)
                    && other.area.pixels() < not_cleared.1.area.pixels()
                {
                    not_cleared = (disposal, other);
                }
            }
            if frame > 1 && matches!(best.0, Disposal::Clear) {
                // The last frame cannot be cleared and blended: one of the two must be worth more.
                let [plain, blended] = self.costs(frame - 1, last);
                let next = |step: &Step| {
                    let [plain, blended] = self.costs(frame, step);
                    plain.min(blended)
                };
                if blended < plain && blended + next(&not_cleared.1) <= plain + next(&best.1) {
                    best = not_cleared;
                }
            }
            last.disposal = best.0;
            steps.push(best.1);
        }
        steps
    }

    /// A pixel that leaves the canvas as it is, for which the format may need one more colour.
    fn transparent(&self, steps: &[Step], format: &mut Format) -> Option<[S; 4]> {
        let bits = self.frames[0].bits;
        let palette = format.color == ColorType::Palette;
        if palette && format.palette[0][3] != 0 {
            if format.palette.len() == 1 << format.depth {
                return None;
            }
            format.palette.insert(0, [0; 4]);
        }
        let colour = match (palette, format.key) {
            (true, _) => {
                let [r, g, b, _] = format.palette[0];
                [r, g, b].map(|value| u16::from(value) * 257)
            }
            // The highest bits are those of the sample.
            (_, Some(key)) => key.map(|value| value << (16 - format.depth)),
            _ if matches!(format.color, ColorType::GrayAlpha | ColorType::Rgba) => [0; 3],
            _ => {
                let colour = self.unused(steps, format)?;
                format.key = Some(colour.map(|value| value >> (16 - format.depth)));
                colour
            }
        };
        let [r, g, b] = colour.map(|value| S::from_u16(value >> (16 - bits)));
        Some([r, g, b, S::default()])
    }

    /// A colour of 16 bits per sample that no written pixel has, for a format without alpha.
    fn unused(&self, steps: &[Step], format: &Format) -> Option<[u16; 3]> {
        let bits = self.frames[0].bits;
        let gray = format.color == ColorType::Gray;
        // A bit for each gray, or for the highest 8 bits of each sample.
        let mut used = vec![0u64; if gray { 1 << 10 } else { 1 << 18 }];
        for (source, step) in self.frames.iter().zip(steps) {
            let Area {
                x,
                y,
                width,
                height,
            } = step.area;
            for y in y..y + height {
                for pixel in &source.row(y).as_chunks::<4>().0[x..][..width] {
                    let [r, g, b] = [0, 1, 2].map(|at| usize::from(scale(pixel[at], bits)));
                    let index = if gray {
                        r
                    } else {
                        r >> 8 << 16 | g >> 8 << 8 | b >> 8
                    };
                    used[index / 64] |= 1 << (index % 64);
                }
            }
        }
        // The colour must be one that the samples and the format can both hold.
        let held = |value: u16| scale(S::from_u16(value >> (16 - bits)), bits) == value;
        if gray {
            let step = 65535 / ((1 << format.depth) - 1);
            let free = |value: &u16| used[usize::from(*value) / 64] >> (value % 64) & 1 == 0;
            let mut values = (0..=u16::MAX).step_by(step);
            return values
                .find(|value| free(value) && held(*value))
                .map(|value| [value; 3]);
        }
        let word = used.iter().position(|&word| word != u64::MAX)?;
        let index = 64 * word as u32 + used[word].trailing_ones();
        let [_, r, g, b] = index.to_be_bytes();
        Some([r, g, b].map(|high| {
            let value = u16::from(high) << 8;
            scale(S::from_u16(value >> (16 - bits)), bits)
        }))
    }

    /// How many new pixels a frame has to compress: as it is, and blended over its canvas. The
    /// second number is the highest one if it cannot be blended.
    fn costs(&self, frame: usize, step: &Step) -> [u64; 2] {
        let Area {
            x,
            y,
            width,
            height,
        } = step.area;
        let (mut before, mut after) = (Vec::new(), Vec::new());
        // The rows above, as they are and with nothing for the pixels that do not change.
        let mut plain_above = vec![None; width];
        let mut clear_above = vec![Some([S::default(); 4]); width];
        let (mut plain_count, mut clear_count) = (0u64, 0u64);
        let mut blends = true;
        for y in y..y + height {
            let before = &self.canvas_row(&step.canvas, y, &mut before)[x..][..width];
            let after = &self.row(frame, y, &mut after)[x..][..width];
            let (mut plain_left, mut clear_left) = (None, Some([S::default(); 4]));
            for (at, (before, &after)) in before.iter().zip(after).enumerate() {
                let changed = *before != after;
                blends &= !changed || after[3] == self.opaque;
                let plain = Some(after);
                let blended = changed.then_some(after);
                plain_count += u64::from(plain != plain_left && plain != plain_above[at]);
                clear_count += u64::from(blended != clear_left && blended != clear_above[at]);
                (plain_left, plain_above[at]) = (plain, plain);
                (clear_left, clear_above[at]) = (blended, blended);
            }
        }
        [plain_count, if blends { clear_count } else { u64::MAX }]
    }

    /// The pixels to write for a frame, with `clear` where nothing changes if it is given.
    fn pixels(&self, frame: usize, step: &Step, clear: Option<[S; 4]>) -> Vec<[S; 4]> {
        let Area {
            x,
            y,
            width,
            height,
        } = step.area;
        let mut out = Vec::with_capacity(step.area.pixels());
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for y in y..y + height {
            let after = &self.row(frame, y, &mut after)[x..][..width];
            let Some(clear) = clear else {
                out.extend_from_slice(after);
                continue;
            };
            let before = &self.canvas_row(&step.canvas, y, &mut before)[x..][..width];
            let pairs = before.iter().zip(after);
            out.extend(pairs.map(|(before, after)| if before == after { clear } else { *after }));
        }
        out
    }
}

/// A delay as a number of seconds divided by another: thousandths if they are exact, otherwise the
/// closest fraction.
fn fraction(delay: Duration) -> Result<[u16; 2], Error> {
    const MOST: u64 = u16::MAX as u64;
    const SECOND: u64 = 1_000_000_000;
    if delay > Duration::from_secs(MOST) {
        return Err(Error::InvalidInput("a delay is above 65,535 seconds"));
    }
    let nanos = delay.as_secs() * SECOND + u64::from(delay.subsec_nanos());
    if let (0, Ok(millis)) = (nanos % 1_000_000, u16::try_from(nanos / 1_000_000)) {
        return Ok([millis, 1000]);
    }
    // The convergents of the continued fraction, each closer than the one before. The last one may
    // stop between two of them to stay in 16 bits.
    let (mut before, mut last) = ([0, 1], [1, 0]);
    let (mut dividend, mut divisor) = (nanos, SECOND);
    while divisor != 0 {
        let whole = dividend / divisor;
        let room = |at: usize| (MOST - before[at]).checked_div(last[at]).unwrap_or(whole);
        let times = whole.min(room(0)).min(room(1));
        let next = [0, 1].map(|at| times * last[at] + before[at]);
        if times < whole {
            let error = |[top, bottom]: [u64; 2]| {
                // Both errors with the same divisor.
                let other = if [top, bottom] == next { last } else { next };
                (top * SECOND).abs_diff(nanos * bottom) * other[1]
            };
            if error(next) < error(last) {
                last = next;
            }
            break;
        }
        (before, last) = (last, next);
        (dividend, divisor) = (divisor, dividend % divisor);
    }
    Ok(last.map(|value| value as u16))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Animation, Image, Options};

    const SPEEDS: [Speed; 4] = [Speed::Fastest, Speed::Fast, Speed::Medium, Speed::Slow];

    /// Encodes frames, checks that they come back, and gives the disposal and the blending of each.
    fn choices<S: Sample + std::fmt::Debug>(frames: &[Image<S>], speed: Speed) -> Vec<(u8, u8)> {
        let frames: Vec<_> = frames
            .iter()
            .map(|image| Frame {
                image: image.clone(),
                delay: Duration::from_millis(40),
            })
            .collect();
        let options = EncodeOptions {
            speed,
            ..EncodeOptions::default()
        };
        let file = encode_animation(&frames, &options).unwrap();
        let decoded = Animation::<S>::new(&file, &Options::new())
            .unwrap()
            .unwrap();
        let mut count = 0;
        for (decoded, frame) in decoded.zip(&frames) {
            let Image {
                bit_depth, data, ..
            } = decoded.unwrap().image;
            let own = u32::from(frame.image.bit_depth);
            let shift = 16 - own;
            assert!(
                data.iter()
                    .zip(&frame.image.data)
                    .all(|(a, b)| if bit_depth == 8 {
                        a.to_u16() == scale(*b, own) >> 8
                    } else {
                        a.to_u16() >> shift == b.to_u16()
                    }),
                "{speed:?}, frame {count}"
            );
            count += 1;
        }
        assert_eq!(count, frames.len());
        let mut rest = &file[8..];
        let mut found = Vec::new();
        while let Some((length, others)) = rest.split_first_chunk::<4>() {
            let (data, others) = others[4..].split_at(u32::from_be_bytes(*length) as usize);
            if rest[4..].starts_with(b"fcTL") {
                found.push((data[24], data[25]));
            }
            rest = &others[4..];
        }
        found
    }

    /// Frames of noise of which one pixel out of 16 changes, opaque or with some clear pixels.
    fn noise<S: Sample>(bit_depth: u8, gray: bool) -> Vec<Image<S>> {
        let mut state = 5u32;
        let mut random = || {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            // Some values are missing.
            S::from_u16(((state >> 16) as u16 >> (16 - bit_depth)) & !1)
        };
        let top = S::from_u16(((1u32 << bit_depth) - 1) as u16);
        let mut data = vec![top; 4 * 64 * 64];
        let mut frames = Vec::new();
        for frame in 0..4 {
            for (at, pixel) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                if frame == 0 || at % 16 == frame {
                    let value = random();
                    *pixel = [value, value, value, top];
                    if !gray {
                        (pixel[1], pixel[2]) = (random(), random());
                    }
                }
            }
            frames.push(Image::new(64, 64, bit_depth, false, data.clone()));
        }
        frames
    }

    #[test]
    fn frames_without_alpha_are_blended_with_a_free_colour() {
        for speed in SPEEDS {
            let over = [(0, 0), (0, 1), (0, 1), (0, 1)];
            for gray in [false, true] {
                assert_eq!(choices(&noise::<u8>(8, gray), speed), over);
                for bit_depth in [10, 16] {
                    assert_eq!(choices(&noise::<u16>(bit_depth, gray), speed), over);
                }
            }
        }
        // Every gray has a use: nothing can mean a pixel that stays the same.
        let mut frames = noise::<u8>(8, true);
        for frame in &mut frames {
            for value in 0..=255 {
                frame.data[4 * usize::from(value)..][..3].fill(value);
            }
        }
        assert_eq!(choices(&frames, Speed::Medium), [(0, 0); 4]);
    }

    #[test]
    fn areas_are_cleared_or_restored() {
        // A sprite that moves over nothing, then over noise that never changes.
        let clear = vec![Image::new(64, 64, 8, true, vec![0; 4 * 64 * 64]); 5];
        let noise = vec![noise::<u8>(8, false).remove(0); 5];
        for (mut frames, expected) in [(clear, 1), (noise, 2)] {
            for (at, frame) in frames.iter_mut().enumerate().skip(1) {
                for y in 8 * at..8 * at + 20 {
                    frame.data[4 * (64 * y + 10 * at)..][..80].fill(255);
                }
            }
            for speed in SPEEDS {
                let disposals = choices(&frames, speed).into_iter().map(|choice| choice.0);
                assert_eq!(
                    disposals.collect::<Vec<_>>(),
                    [0, expected, expected, expected, 0]
                );
            }
        }
    }

    #[test]
    fn blended_frames_are_not_cleared() {
        // Noise on the left, of which some pixels change before all of it goes. On the right, more
        // noise comes at the same time, maybe behind some that never changes.
        let noise = noise::<u8>(8, false).remove(0);
        let frame = |number: usize, middle: bool| {
            let mut image = noise.clone();
            image.has_alpha = true;
            for at in 0..64 * 64 {
                let (x, y) = (at % 64, at / 64);
                if number == 1 && x < 16 && (x + 5 * y) % 16 == 0 {
                    image.data.copy_within(4 * at + 128..4 * at + 131, 4 * at);
                }
                let shown = match x {
                    0..16 => number < 2,
                    16..48 => middle,
                    _ => middle && number == 2,
                };
                if !shown {
                    image.data[4 * at..][..4].fill(0);
                }
            }
            image
        };
        for speed in SPEEDS {
            for (middle, expected) in [(false, (0, 1)), (true, (1, 0))] {
                let frames = [0, 1, 2].map(|number| frame(number, middle));
                assert_eq!(choices(&frames, speed), [(0, 0), expected, (0, 0)]);
            }
        }
    }

    #[test]
    fn delays_take_the_closest_fraction() {
        let nanos = Duration::from_nanos;
        for (delay, expected) in [
            (Duration::ZERO, [0, 1000]),
            (Duration::from_millis(40), [40, 1000]),
            (Duration::from_millis(65_535), [65_535, 1000]),
            (Duration::from_millis(65_540), [3277, 50]),
            (Duration::from_secs(100), [100, 1]),
            (Duration::from_secs(65_535), [65_535, 1]),
            (nanos(33_333_333), [1, 30]),
            (nanos(33_366_667), [1001, 30_000]),
            (nanos(500_000_000_000 / 3), [500, 3]),
            (nanos(1), [0, 1]),
            (nanos(65_534_700_000_000), [65_535, 1]),
        ] {
            assert_eq!(fraction(delay), Ok(expected), "{delay:?}");
        }
        assert!(fraction(Duration::from_secs(65_535) + nanos(1)).is_err());

        // Against every fraction of a small part of the numbers.
        let mut state = 9u64;
        for _ in 0..200 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(7);
            let delay = nanos((state >> 20) % 3_000_000_000);
            let seconds = delay.as_secs_f64();
            let error = |top: f64, bottom: f64| (top / bottom - seconds).abs();
            let [top, bottom] = fraction(delay).unwrap().map(f64::from);
            let best = (1..=65_535)
                .map(f64::from)
                .map(|bottom| error((seconds * bottom).round().min(65_535.0), bottom))
                .fold(f64::MAX, f64::min);
            assert!(error(top, bottom) <= best + 1e-15, "{delay:?}");
        }
    }

    #[test]
    fn small_samples_are_only_for_whole_rows() {
        // Four grays, one of them for the clear pixels.
        let gray = |level: u8| {
            [
                level * 85,
                level * 85,
                level * 85,
                if level == 2 { 0 } else { 255 },
            ]
        };
        let data = (0..20 * 20).flat_map(|at| gray((at * at / 7 % 4) as u8));
        let first = Image::<u8>::new(20, 20, 8, true, data.collect());
        for (width, depth) in [(20, 2), (3, 8)] {
            let mut second = first.clone();
            for pixel in second.data[4 * 20 * 5..].as_chunks_mut::<4>().0[..width].iter_mut() {
                *pixel = gray((pixel[0] / 85 + 1) % 4);
            }
            let frames = [first.clone(), second].map(|image| Frame {
                image,
                delay: Duration::ZERO,
            });
            for speed in &SPEEDS[1..] {
                choices(&frames.each_ref().map(|frame| frame.image.clone()), *speed);
                let options = EncodeOptions {
                    speed: *speed,
                    ..EncodeOptions::default()
                };
                let file = encode_animation(&frames, &options).unwrap();
                // The depth and the colour type.
                assert_eq!(file[24..26], [depth, 0]);
            }
        }
    }
}
