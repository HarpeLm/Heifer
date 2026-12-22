//! Animations: the `ANIM` and `ANMF` chunks (RFC 9649 §2.7.1.1).

mod canvas;
mod wash;

use std::borrow::Cow;

use heifer_webp_dec::vp8::{YuvImage, decode_with_threads};

use crate::still::{Config, Image, check_size, fill_hidden, has_alpha};
use crate::vp8l::threads::{effective, map};
use crate::{Error, SpeedPreset, alpha, riff, vp8, vp8l};
use canvas::{Area, BLOCK, Canvas};
use wash::{Step, Wash};

/// Longest time that a frame can last, in milliseconds.
const MAX_DURATION: u32 = (1 << 24) - 1;

/// Pixels of lossless frames to gather for each thread before encoding them together.
const BATCH_PIXELS: usize = 1 << 19;

/// Pixels, and [fresh ones](AnimationEncoder::fresh_pixels), of a frame that takes little time to
/// encode without loss.
const SMALL: usize = 1 << 15;
const SIMPLE: usize = 512;

/// Bytes for each of the [fresh pixels](AnimationEncoder::fresh_pixels) of usual drawings.
const DRAWING: f32 = 0.7;

/// Bytes that a lossy frame should take to try a wash instead: these take a few hundreds.
const WORTH_WASHING: f32 = 1024.0;

/// Flags of the `ANMF` chunk.
const DISPOSE: u8 = 1;
const NO_BLEND: u8 = 2;

/// Encodes an animation as a WebP file, from pictures of the whole canvas pushed one at a time.
///
/// Only what changes from a picture to the next is coded. Lossless animations show the pictures
/// exactly, but do not keep the colours of fully transparent pixels. Lossy ones leave the changes
/// that are too small for their quality until they add up, and code some frames without loss when
/// that is smaller.
///
/// ```
/// use heifer_webp_enc::{AnimationEncoder, Config};
///
/// let mut animation = AnimationEncoder::new(16, 16, &Config::default())?.with_loop_count(3);
/// animation.push(&[255, 0, 0, 255].repeat(256), 100)?;
/// animation.push(&[0, 0, 255, 255].repeat(256), 40)?;
/// let file = animation.finish()?;
/// # Ok::<(), heifer_webp_enc::Error>(())
/// ```
#[derive(Debug)]
pub struct AnimationEncoder<'a> {
    width: usize,
    height: usize,
    config: Config<'a>,
    loop_count: u16,
    canvas: Canvas,
    /// The last ones may still have to be encoded.
    frames: Vec<Frame>,
    /// Pixels of the frames to encode.
    waiting: usize,
    /// How far lossy frames may lag behind a uniform change, in levels: more at low qualities.
    tolerance: f32,
    rates: Rates,
    /// The last lossy image as decoders get it.
    shown: Option<YuvImage>,
}

/// A frame of the file.
#[derive(Debug)]
struct Frame {
    area: Area,
    duration: u32,
    /// Whether to clear the area after showing it.
    dispose: bool,
    content: Content,
}

#[derive(Debug)]
enum Content {
    /// Ways to show the same thing: the smallest will do.
    Waiting(Vec<Pixels>),
    Encoded {
        blend: bool,
        has_alpha: bool,
        image: Image,
    },
}

/// Pixels of the area of a frame, and how to code them.
#[derive(Debug)]
struct Pixels {
    rgba: Vec<u8>,
    /// Whether fully transparent pixels leave what was shown before.
    blend: bool,
}

/// What the frames of a lossy animation took, to foresee what the next ones will.
#[derive(Debug)]
struct Rates {
    /// Bytes for each pixel that changes, with loss.
    lossy: f32,
    /// Bytes for each of the [fresh pixels](AnimationEncoder::fresh_pixels), without loss.
    lossless: f32,
}

/// What a frame has to change.
struct Change {
    /// The blocks of the canvas to code again.
    again: Vec<bool>,
    area: Area,
    /// Whether all the pixels that change become opaque.
    opaque: bool,
    /// Whether to leave some pixels by blending, which is exact for opaque ones only.
    blend: bool,
    /// How many pixels change.
    changed: usize,
    /// About how many have to be coded.
    cost: usize,
}

impl Change {
    /// What to change in a canvas to show `source`, given the blocks to code again; none when these
    /// are the same.
    fn between(canvas: &Canvas, source: &[u8], again: Vec<bool>, width: usize) -> Option<Self> {
        let mut area: Option<Area> = None;
        let mut changed = 0;
        let mut opaque = true;
        for y in 0..source.len() / (width * 4) {
            for (x, new) in canvas.changes(source, &again, width, y) {
                changed += 1;
                opaque &= new[3] == 255;
                let pixel = Area {
                    x: x & !1,
                    y: y & !1,
                    right: x + 1,
                    bottom: y + 1,
                };
                area = Some(area.map_or(pixel, |area| area.union(pixel)));
            }
        }
        let area = area?;
        let blend = opaque && changed < area.pixels();
        let cost = if blend {
            changed
        } else {
            let visible = |row: std::ops::Range<usize>| {
                source[row].chunks_exact(4).filter(|px| px[3] != 0).count()
            };
            area.rows(width).map(visible).sum()
        };
        // Even pixels that are left, or transparent, take some bits.
        let cost = cost + area.pixels() / 8;
        Some(Self {
            again,
            area,
            opaque,
            blend,
            changed,
            cost,
        })
    }
}

impl Content {
    fn encoded(pixels: &Pixels, image: Image) -> Self {
        Self::Encoded {
            blend: pixels.blend,
            has_alpha: has_alpha(&pixels.rgba),
            image,
        }
    }
}

/// Ways to code a change without loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// All the pixels of its area.
    All,
    /// Only the pixels that change, where the others can be left.
    Changes,
}

/// The quality for pictures of at most this opacity to look no worse than opaque ones: errors show in
/// proportion to it. Goes half the way, as faint details show less too.
fn quality_at(quality: f32, opacity: u8) -> f32 {
    let step = vp8::quantizer_step(quality) * (255.0 / f32::from(opacity.max(1))).sqrt();
    let lower = (0..quality as u32).rev().map(|quality| quality as f32);
    lower
        .take_while(|&quality| vp8::quantizer_step(quality) <= step)
        .last()
        .unwrap_or(quality)
}

impl<'a> AnimationEncoder<'a> {
    /// Starts an animation that loops forever, on a canvas of this size. `config` applies to all
    /// frames; its metadata go to the file.
    pub fn new(width: u32, height: u32, config: &Config<'a>) -> Result<Self, Error> {
        check_size(width, height)?;
        config.check()?;
        Ok(Self {
            width: width as usize,
            height: height as usize,
            config: *config,
            loop_count: 0,
            canvas: Canvas::new(
                vec![0; width as usize * height as usize * 4],
                width as usize,
                !config.lossless,
            ),
            frames: Vec::new(),
            waiting: 0,
            tolerance: (1.0 + vp8::quantizer_step(config.quality) / 5.0).min(10.0),
            rates: Rates {
                lossy: 0.0,
                lossless: DRAWING,
            },
            shown: None,
        })
    }

    /// Sets how many times to play the animation; `0` means forever.
    #[must_use]
    pub fn with_loop_count(mut self, loop_count: u16) -> Self {
        self.loop_count = loop_count;
        self
    }

    /// Adds a picture of the whole canvas, in RGBA, shown for `duration_ms` milliseconds: less than
    /// 2²⁴.
    pub fn push(&mut self, rgba: &[u8], duration_ms: u32) -> Result<(), Error> {
        if rgba.len() as u64 != self.width as u64 * self.height as u64 * 4 {
            return Err(Error::InvalidInput("the pixels do not match the size"));
        }
        if duration_ms > MAX_DURATION {
            return Err(Error::InvalidInput("a frame lasts 2^24 ms or more"));
        }
        // What is under fully transparent pixels does not count as a change.
        let hidden = |px: &[u8]| px[3] == 0 && px != [0; 4];
        let mut source = Cow::Borrowed(rgba);
        if source.chunks_exact(4).any(hidden) {
            let pixels = source.to_mut().chunks_exact_mut(4);
            pixels.filter(|px| hidden(px)).for_each(|px| px.fill(0));
        }
        let plan = |canvas: &mut Canvas| {
            let again = canvas.settle(&source, self.width, self.tolerance, duration_ms);
            Change::between(canvas, &source, again, self.width)
        };
        let last = self.frames.last_mut();
        let before = self.canvas.debts.clone();
        let Some(mut best) = plan(&mut self.canvas) else {
            if let Some(last) = last
                && last.duration + duration_ms <= MAX_DURATION
            {
                last.duration += duration_ms;
                return Ok(());
            }
            return self.add_nothing(duration_ms);
        };
        // Blending cannot make pixels transparent, but clearing the previous frame may.
        if let Some(last) = last
            && !best.opaque
        {
            let mut cleared = self.canvas.clone();
            cleared.debts = before;
            cleared.clear(last.area, self.width);
            let new = plan(&mut cleared);
            if new.as_ref().is_none_or(|new| new.cost < best.cost) {
                last.dispose = true;
                self.canvas = cleared;
                let Some(new) = new else {
                    return self.add_nothing(duration_ms);
                };
                best = new;
            }
        }
        self.add(&best, &source, duration_ms)
    }

    /// Adds a frame that changes nothing.
    fn add_nothing(&mut self, duration: u32) -> Result<(), Error> {
        let area = Area {
            x: 0,
            y: 0,
            right: 1,
            bottom: 1,
        };
        let pixels = Pixels {
            rgba: vec![0; 4],
            blend: true,
        };
        self.wait(area, vec![pixels], duration)
    }

    /// Adds a frame for a change to `source`.
    fn add(&mut self, change: &Change, source: &[u8], duration: u32) -> Result<(), Error> {
        if !self.config.lossless {
            return self.add_lossy(change, source, duration);
        }
        // Both are worth a try, unless the pixels to leave are few or most of the drawing.
        let limit = 3 * change.changed;
        let ways: &[Way] = if !change.blend || change.changed > change.area.pixels() / 4 * 3 {
            &[Way::All]
        } else if self.fresh_pixels(change, source, Way::All, limit) > limit {
            &[Way::Changes]
        } else {
            &[Way::All, Way::Changes]
        };
        let pixels = |&way| self.pixels(change, source, way);
        let ways = ways.iter().map(pixels).collect();
        self.canvas.coded.copy_from_slice(source);
        self.wait(change.area, ways, duration)
    }

    /// The pixels of a row of the area of a change, coded in some way.
    fn row(&self, change: &Change, source: &[u8], way: Way, y: usize, out: &mut [u8]) {
        let area = change.area;
        if way == Way::All {
            let row = (y * self.width + area.x) * 4;
            out.copy_from_slice(&source[row..row + out.len()]);
            return;
        }
        out.fill(0);
        for (x, new) in self.canvas.changes(source, &change.again, self.width, y) {
            out[(x - area.x) * 4..][..4].copy_from_slice(new);
        }
    }

    /// The pixels of the area of a change, coded in some way.
    fn pixels(&self, change: &Change, source: &[u8], way: Way) -> Pixels {
        let area = change.area;
        let mut rgba = vec![0; area.pixels() * 4];
        for (y, out) in (area.y..).zip(rgba.chunks_exact_mut(area.width() * 4)) {
            self.row(change, source, way, y, out);
        }
        match way {
            Way::All => Pixels { rgba, blend: false },
            Way::Changes => self.blended(area, rgba, source),
        }
    }

    /// Pixels to blend with the canvas, or all those of the area where that would not give the alpha
    /// of `source` exactly.
    fn blended(&self, area: Area, rgba: Vec<u8>, source: &[u8]) -> Pixels {
        if self.canvas.blends_to(source, area, &rgba, self.width) {
            return Pixels { rgba, blend: true };
        }
        Pixels {
            rgba: area.crop(source, self.width),
            blend: false,
        }
    }

    /// Visible pixels that differ from the ones to their left and above: about the bytes that a
    /// drawing takes without loss. Stops counting over `limit`.
    fn fresh_pixels(&self, change: &Change, source: &[u8], way: Way, limit: usize) -> usize {
        let mut count = 0;
        let [mut row, mut above] = [0, 1].map(|_| vec![0; change.area.width() * 4]);
        for y in change.area.y..change.area.bottom {
            self.row(change, source, way, y, &mut row);
            let mut left = [0; 4];
            for (px, above) in row.as_chunks().0.iter().zip(above.as_chunks().0) {
                count += usize::from(px[3] != 0 && *px != left && px != above);
                left = *px;
            }
            if count > limit {
                break;
            }
            std::mem::swap(&mut row, &mut above);
        }
        count
    }

    /// [`add`](Self::add) for lossy animations.
    fn add_lossy(&mut self, change: &Change, source: &[u8], duration: u32) -> Result<(), Error> {
        // Drawings, and changes of a few pixels, are often smaller without loss. Tried first when
        // they should be much smaller.
        let expected = self.rates.lossy * change.changed as f32;
        let limit = match 2.0 * expected.max(WORTH_WASHING) / self.rates.lossless {
            _ if expected == 0.0 => usize::MAX,
            limit => limit as usize,
        };
        let ways = [Way::All, Way::Changes].into_iter();
        let mut ways: Vec<_> = ways
            .filter(|&way| way == Way::All || change.blend)
            .map(|way| (self.fresh_pixels(change, source, way, limit), way))
            .collect();
        ways.sort_by_key(|way| way.0);
        let simple = ways[0].0 as f32 * self.rates.lossless < WORTH_WASHING;
        let mut lossless = self.encode_lossless(change, source, &ways, expected * 0.5)?;
        let small = |image: &Image| (image.len() as f32) < expected * 0.75;
        let mut lossy = None;
        if !lossless.as_ref().is_some_and(|(_, image)| small(image)) {
            if change.opaque && !simple && expected > WORTH_WASHING {
                let (width, tolerance) = (self.width, self.tolerance);
                if let Some(wash) =
                    Wash::find(&self.canvas, source, &change.again, width, tolerance)
                {
                    return self.add_wash(&wash, source, duration);
                }
            }
            let blocks = change.area.whole_blocks(self.width, self.height);
            let mut rgba = blocks.crop(source, self.width);
            let leave = |rgba| (self.canvas).leave_blocks(rgba, &change.again, blocks, self.width);
            // A mask takes more than it saves when the area has few pixels to leave.
            let dense = |blocks| change.area.pixels() <= blocks * BLOCK * BLOCK;
            let (area, mut pixels) = if change.blend && !dense(leave(&mut rgba)) {
                (blocks, self.blended(blocks, rgba, source))
            } else {
                (change.area, self.pixels(change, source, Way::All))
            };
            let (image, colours) = self.encode_lossy(area, &mut pixels)?;
            self.rates.lossy = image.len() as f32 / change.changed as f32;
            if lossless.is_none() {
                lossless = self.encode_lossless(change, source, &ways, image.len() as f32)?;
            }
            lossless = lossless.filter(|(_, lossless)| lossless.len() < image.len());
            lossy = Some((area, pixels, image, colours));
        }
        let (area, content) = if let Some((pixels, mut image)) = lossless {
            let area = change.area;
            if self.config.speed == SpeedPreset::Slow {
                let config = self.config.with_lossless(true);
                let (width, height) = (area.width() as u32, area.height() as u32);
                image = Image::encode(width, height, &pixels.rgba, &config, false)?;
            }
            self.canvas.draw(area, self.width, &pixels, &pixels.rgba);
            (area, Content::encoded(&pixels, image))
        } else if let Some((area, pixels, image, colours)) = lossy {
            self.canvas.draw(area, self.width, &pixels, &colours);
            (area, Content::encoded(&pixels, image))
        } else {
            return Ok(());
        };
        self.frames.push(Frame {
            area,
            duration,
            dispose: false,
            content,
        });
        Ok(())
    }

    /// Adds a frame with a wash.
    fn add_wash(&mut self, wash: &Wash, source: &[u8], duration: u32) -> Result<(), Error> {
        let steps = self.canvas.blocks.iter().zip(&wash.steps);
        let mut area: Option<Area> = None;
        let mut rgba = vec![0; source.len()];
        for (&block, step) in steps.clone().filter(|(_, step)| **step != Step::Leave) {
            area = Some(area.map_or(block, |area| area.union(block)));
            for row in block.rows(self.width) {
                match step {
                    Step::Wash => rgba[row].as_chunks_mut().0.fill(wash.layer),
                    // The translucent pixels do not change.
                    _ => {
                        let pixels = rgba[row.clone()].as_chunks_mut().0.iter_mut();
                        let source = source[row].as_chunks::<4>().0;
                        for (px, new) in pixels.zip(source).filter(|(_, new)| new[3] == 255) {
                            *px = *new;
                        }
                    }
                }
            }
        }
        let Some(area) = area else {
            return self.add_nothing(duration);
        };
        let mut pixels = self.blended(area, area.crop(&rgba, self.width), source);
        let image = if wash.steps.contains(&Step::Code) {
            let (image, colours) = self.encode_lossy(area, &mut pixels)?;
            self.canvas.draw(area, self.width, &pixels, &colours);
            image
        } else {
            self.canvas.draw(area, self.width, &pixels, &pixels.rgba);
            let config = self
                .config
                .with_lossless(true)
                .with_speed(SpeedPreset::Fast);
            let (width, height) = (area.width() as u32, area.height() as u32);
            Image::encode(width, height, &pixels.rgba, &config, false)?
        };
        self.frames.push(Frame {
            area,
            duration,
            dispose: false,
            content: Content::encoded(&pixels, image),
        });
        Ok(())
    }

    /// Encodes without loss those of `ways` that may take less than `limit` bytes, given their
    /// [`fresh_pixels`](Self::fresh_pixels), the fewest first. Gives the smallest.
    fn encode_lossless(
        &mut self,
        change: &Change,
        source: &[u8],
        ways: &[(usize, Way)],
        limit: f32,
    ) -> Result<Option<(Pixels, Image)>, Error> {
        let area = change.area;
        let quick = area.pixels() < SMALL && ways[0].0 < SIMPLE;
        let (tries, speed) = match self.config.speed {
            SpeedPreset::Fast => (1, SpeedPreset::Fast),
            SpeedPreset::Medium if !quick => (1, SpeedPreset::Fast),
            _ => (2, SpeedPreset::Medium),
        };
        let config = self.config.with_lossless(true).with_speed(speed);
        let limit = limit / self.rates.lossless;
        let mut best: Option<(Pixels, Image)> = None;
        for &(fresh, way) in ways.iter().take(tries) {
            // The rate says little of small frames, which are mostly headers.
            if !quick && fresh as f32 >= limit {
                break;
            }
            let (width, height) = (area.width() as u32, area.height() as u32);
            let pixels = self.pixels(change, source, way);
            let image = Image::encode(width, height, &pixels.rgba, &config, false)?;
            self.rates.lossless = image.len() as f32 / fresh.max(1) as f32;
            if best.as_ref().is_none_or(|(_, b)| image.len() < b.len()) {
                best = Some((pixels, image));
            }
        }
        if best.is_none() && self.rates.lossless > DRAWING {
            // Tries again after a while.
            self.rates.lossless *= 0.95;
        }
        Ok(best)
    }

    /// Encodes a lossy image, and gives the colours that decoders get. Changes those of the pixels
    /// that are fully transparent.
    fn encode_lossy(&mut self, area: Area, pixels: &mut Pixels) -> Result<(Image, Vec<u8>), Error> {
        let (width, height) = (area.width() as u32, area.height() as u32);
        let Config { speed, threads, .. } = self.config;
        let alpha = if !has_alpha(&pixels.rgba) {
            None
        } else if let Some(mut mask) = vp8l::encode_mask(area.width(), &pixels.rgba) {
            mask.insert(0, alpha::VP8L);
            Some(mask)
        } else {
            let alpha: Vec<u8> = pixels.rgba.chunks_exact(4).map(|px| px[3]).collect();
            Some(alpha::encode(width, height, &alpha, speed, threads)?)
        };
        let opacity = pixels.rgba.chunks_exact(4).map(|px| px[3]).max();
        let config = vp8::Config::default()
            .with_quality(quality_at(self.config.quality, opacity.unwrap_or(255)))
            .with_speed(speed)
            .with_threads(threads);
        let rgba = std::mem::take(&mut pixels.rgba);
        pixels.rgba = fill_hidden(area.width(), rgba.into()).into_owned();
        let (data, planes) = vp8::encode_shown(width, height, &pixels.rgba, &config)?;
        let mut shown = match self.shown.take() {
            Some(shown) => shown,
            // Only the decoder makes such pictures.
            None => decode_with_threads(&data, u64::MAX, threads)
                .map_err(|_| Error::Unsupported("a frame that cannot be decoded"))?,
        };
        (shown.width, shown.height) = (width, height);
        [shown.y, shown.u, shown.v] = planes;
        let colours = shown.to_rgba_with_threads(threads);
        self.shown = Some(shown);
        let image = Image {
            alpha,
            lossless: false,
            data,
        };
        Ok((image, colours))
    }

    /// Adds a frame to encode later, without loss.
    fn wait(&mut self, area: Area, ways: Vec<Pixels>, duration: u32) -> Result<(), Error> {
        self.waiting += area.pixels() * ways.len();
        self.frames.push(Frame {
            area,
            duration,
            dispose: false,
            content: Content::Waiting(ways),
        });
        if self.waiting >= BATCH_PIXELS * effective(self.config.threads) {
            return self.encode_waiting();
        }
        Ok(())
    }

    /// Encodes the lossless frames that wait, all at the same time.
    fn encode_waiting(&mut self) -> Result<(), Error> {
        self.waiting = 0;
        let mut jobs = Vec::new();
        for (index, frame) in self.frames.iter().enumerate() {
            if let Content::Waiting(ways) = &frame.content {
                jobs.extend(ways.iter().map(|way| (index, frame.area, way)));
            }
        }
        let threads = effective(self.config.threads);
        let together = threads.min(jobs.len()).max(1);
        let config = self.config.with_lossless(true);
        let config = config.with_threads(threads.div_ceil(together));
        let images = map(jobs.len(), together, |i| {
            let (_, area, way) = jobs[i];
            let (width, height) = (area.width() as u32, area.height() as u32);
            Image::encode(width, height, &way.rgba, &config, false)
        });
        let mut smallest: Vec<(usize, Content, usize)> = Vec::new();
        for ((index, _, way), image) in jobs.into_iter().zip(images) {
            let image = image?;
            let len = image.len();
            match smallest.last() {
                Some(last) if last.0 == index && last.2 <= len => continue,
                Some(last) if last.0 == index => smallest.pop(),
                _ => None,
            };
            smallest.push((index, Content::encoded(way, image), len));
        }
        for (index, content, _) in smallest {
            self.frames[index].content = content;
        }
        Ok(())
    }

    /// Encodes what is left and gives the file. An animation without frames is an error.
    pub fn finish(mut self) -> Result<Vec<u8>, Error> {
        if self.frames.is_empty() {
            return Err(Error::InvalidInput("the animation has no frames"));
        }
        self.encode_waiting()?;
        let mut flags = riff::HAS_ANIMATION;
        let mut payloads = Vec::with_capacity(self.frames.len());
        for frame in &self.frames {
            let Content::Encoded {
                blend,
                has_alpha,
                image,
            } = &frame.content
            else {
                continue;
            };
            if *has_alpha {
                flags |= riff::HAS_ALPHA;
            }
            let area = frame.area;
            let mut payload = Vec::with_capacity(16 + image.len());
            for value in [area.x / 2, area.y / 2, area.width() - 1, area.height() - 1] {
                riff::push_u24(&mut payload, value as u32);
            }
            riff::push_u24(&mut payload, frame.duration);
            let no_blend = if *blend { 0 } else { NO_BLEND };
            payload.push(no_blend | if frame.dispose { DISPOSE } else { 0 });
            for (fourcc, data) in image.chunks() {
                riff::push_chunk(&mut payload, fourcc, data);
            }
            payloads.push(payload);
        }
        // Transparent background: viewers that draw it do as those that ignore it.
        let mut header = vec![0; 4];
        header.extend(self.loop_count.to_le_bytes());
        let mut chunks: Vec<riff::Chunk<'_>> = vec![(*b"ANIM", &header)];
        chunks.extend(payloads.iter().map(|payload| (*b"ANMF", &payload[..])));
        let Config { icc, exif, xmp, .. } = self.config;
        let (width, height) = (self.width as u32, self.height as u32);
        riff::extended(width, height, flags, [icc, exif, xmp], &chunks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translucent_pictures_take_a_lower_quality() {
        assert_eq!(quality_at(75.0, 255), 75.0);
        assert_eq!(quality_at(0.0, 9), 0.0);
        let step = |opacity| vp8::quantizer_step(quality_at(75.0, opacity));
        assert!(step(128) > step(255) && step(20) > step(128));
        // Even times the opacity, no error is larger than those of opaque pictures.
        for opacity in 0..=255 {
            assert!(step(opacity) * f32::from(opacity) <= step(255) * 255.0);
        }
    }

    #[test]
    fn frames_that_would_blend_to_another_alpha_replace() {
        let mut animation = AnimationEncoder::new(8, 8, &Config::default()).unwrap();
        animation.canvas = Canvas::new([9, 9, 9, 50].repeat(64), 8, true);
        let area = animation.canvas.blocks[0];
        let source = [1, 2, 3, 44].repeat(64);
        let pixels = animation.blended(area, source.clone(), &source);
        assert!(!pixels.blend && pixels.rgba == source);
        // Nor where they should become transparent.
        let source = vec![0; 256];
        assert!(!animation.blended(area, source.clone(), &source).blend);
        let source = [1, 2, 3, 255].repeat(64);
        assert!(animation.blended(area, source.clone(), &source).blend);
    }
}
