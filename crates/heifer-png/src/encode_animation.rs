//! Encoding of animations: only what changes from one frame to the next is written.

use std::time::Duration;

use crate::encode::{PART_BYTES, SIGNATURE, check, image_source, write_header, write_pixels};
use crate::filter::filter;
use crate::parallel::{for_each, threads};
use crate::reduce::{Format, Reduced, Source, smallest_format};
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
struct Step {
    canvas: Canvas,
    area: Area,
    disposal: Disposal,
    /// Whether the frame is blended over the canvas, with transparent pixels where nothing
    /// changes.
    over: bool,
    /// The number of its first chunk.
    sequence: u32,
    /// Its chunks.
    chunks: Vec<u8>,
}

/// Encodes frames of the same size and depth as an animated PNG file, whose first frame is the
/// image that viewers without support for animations show.
///
/// Delays are at most 65,535 seconds. Those that are not whole milliseconds take the closest
/// fraction of 16-bit numbers.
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
    let Source {
        width,
        height,
        bits,
        ..
    } = sources[0];

    let search = options.speed != Speed::Fastest;
    let allowed = allowed_colours(&options.metadata)?;
    let (mut format, _) = smallest_format(&sources, allowed, search, options.max_threads)?;
    let animation = Animation {
        frames: &sources,
        opaque: S::from_u16(first.image.max_value()),
    };
    let mut steps = animation.steps();
    let clear = transparent(&format, bits);
    let pixels: usize = steps.iter().map(|step| step.area.pixels()).sum();
    let count = threads(options.max_threads, steps.len(), pixels);
    if let Some(clear) = clear {
        for_each(
            count,
            steps.iter_mut().enumerate().skip(1),
            || (),
            |(), (index, step)| {
                step.over = animation.blends(index, step, clear);
                Ok(())
            },
        )?;
    }
    if format.color == ColorType::Palette
        && format.palette[0][3] != 0
        && steps.iter().any(|step| step.over)
    {
        format.palette.insert(0, [0; 4]);
    }

    number(&mut steps, &format)?;

    // The frames share the threads, then the parts of each one share what is left.
    let inner_threads = threads(options.max_threads, usize::MAX, pixels).div_ceil(count);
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
    for_each(
        count,
        steps.iter_mut().enumerate(),
        || (),
        |(), (index, step)| {
            step.chunks = encode(index, step, step.over)?;
            if step.over && options.speed == Speed::Slow {
                let whole = encode(index, step, false)?;
                if whole.len() < step.chunks.len() {
                    step.chunks = whole;
                }
            }
            Ok(())
        },
    )?;

    let mut out = SIGNATURE.to_vec();
    let (width, height) = (width as u32, height as u32);
    write_header(&mut out, width, height, &format, &options.metadata)?;
    let numbers = [frames.len() as u32, options.plays].map(u32::to_be_bytes);
    chunk(&mut out, b"acTL", &[numbers.as_flattened()])?;
    out.reserve(steps.iter().map(|step| step.chunks.len()).sum::<usize>() + 12);
    for step in steps {
        out.extend_from_slice(&step.chunks);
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

/// A pixel that leaves the canvas as it is, if the format has one or has room for one.
fn transparent<S: Sample>(format: &Format, bits: u32) -> Option<[S; 4]> {
    let colour = match format.color {
        ColorType::Rgba | ColorType::GrayAlpha => [0; 3],
        ColorType::Palette => match format.palette[0] {
            [r, g, b, 0] => [r, g, b].map(|value| (u16::from(value) * 257) >> (16 - bits)),
            _ if format.palette.len() < 1 << format.depth => [0; 3],
            _ => return None,
        },
        ColorType::Gray | ColorType::Rgb => format.key?.map(|value| {
            let depth = format.depth as u32;
            if depth < bits {
                value << (bits - depth)
            } else {
                value >> (depth - bits)
            }
        }),
    };
    let [r, g, b] = colour.map(S::from_u16);
    Some([r, g, b, S::default()])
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

    /// The area of every frame, and the disposal of the one before that makes it the smallest.
    fn steps(&self) -> Vec<Step> {
        let Source { width, height, .. } = self.frames[0];
        let step = |canvas, area| Step {
            canvas,
            area,
            disposal: Disposal::Keep,
            over: false,
            sequence: 0,
            chunks: Vec::new(),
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
            let mut canvas = kept;
            let mut area = self.changes(&kept, frame);
            // Nothing comes before the first frame that could be restored.
            let others = [(Disposal::Clear, cleared), (Disposal::Restore, last.canvas)];
            for (disposal, other) in others.into_iter().take(if frame == 1 { 1 } else { 2 }) {
                let changes = self.changes(&other, frame);
                if changes.pixels() < area.pixels() {
                    (last.disposal, canvas, area) = (disposal, other, changes);
                }
            }
            steps.push(step(canvas, area));
        }
        steps
    }

    /// Whether a frame can be blended over its canvas, and has then less new pixels to compress.
    fn blends(&self, frame: usize, step: &Step, clear: [S; 4]) -> bool {
        let Area {
            x,
            y,
            width,
            height,
        } = step.area;
        let (mut before, mut after) = (Vec::new(), Vec::new());
        // The rows above, as they are and with the transparent pixels.
        let mut plain_above = vec![None; width];
        let mut clear_above = vec![None; width];
        let (mut plain_count, mut clear_count) = (0u64, 0u64);
        for y in y..y + height {
            let before = &self.canvas_row(&step.canvas, y, &mut before)[x..][..width];
            let after = &self.row(frame, y, &mut after)[x..][..width];
            let (mut plain_left, mut clear_left) = (None, None);
            for (at, (before, &after)) in before.iter().zip(after).enumerate() {
                let changed = *before != after;
                if changed && after[3] != self.opaque {
                    return false;
                }
                let plain = Some(after);
                let blended = Some(if changed { after } else { clear });
                plain_count += u64::from(plain != plain_left && plain != plain_above[at]);
                clear_count += u64::from(blended != clear_left && blended != clear_above[at]);
                (plain_left, plain_above[at]) = (plain, plain);
                (clear_left, clear_above[at]) = (blended, blended);
            }
        }
        clear_count < plain_count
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
}
