//! Animations: the `ANIM` and `ANMF` chunks (RFC 9649 §2.7.1.1).

mod canvas;
mod wash;

use heifer_webp_dec::vp8::{YuvImage, decode_with_threads};

use crate::still::{Config, Image, check_size, fill_hidden, has_alpha};
use crate::vp8l::threads::{effective, map};
use crate::{Error, SpeedPreset, alpha, riff, vp8, vp8l};
use canvas::{Area, Canvas};
use wash::{Step, Wash};

/// Longest time that a frame can last, in milliseconds.
const MAX_DURATION: u32 = (1 << 24) - 1;

/// Pixels of lossless frames to gather before encoding them together.
const BATCH_PIXELS: usize = 1 << 24;

/// Pixels, and [`fresh_pixels`], of a frame that takes little time to encode without loss.
const SMALL: usize = 1 << 15;
const SIMPLE: usize = 512;

/// Bytes for each of the [`fresh_pixels`] of usual drawings.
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
    /// Bytes for each of the [`fresh_pixels`], without loss.
    lossless: f32,
}

/// What a frame has to change.
struct Change {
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
    /// Compares two canvases; none when they are the same.
    fn between(old: &[u8], new: &[u8], width: usize) -> Option<Self> {
        let mut area: Option<Area> = None;
        let mut changed = 0;
        let mut opaque = true;
        let rows = old.chunks_exact(width * 4).zip(new.chunks_exact(width * 4));
        for (y, (old, new)) in rows.enumerate() {
            if old == new {
                continue;
            }
            let (mut first, mut last) = (usize::MAX, 0);
            for (x, (a, b)) in old.chunks_exact(4).zip(new.chunks_exact(4)).enumerate() {
                if a != b {
                    first = first.min(x);
                    last = x;
                    changed += 1;
                    opaque &= b[3] == 255;
                }
            }
            let area = area.get_or_insert(Area {
                x: first,
                y: y & !1,
                right: 0,
                bottom: 0,
            });
            area.x = area.x.min(first & !1);
            area.right = area.right.max(last + 1);
            area.bottom = y + 1;
        }
        let area = area?;
        let blend = opaque && changed < area.pixels();
        let cost = if blend {
            changed
        } else {
            let visible = |row: std::ops::Range<usize>| {
                new[row].chunks_exact(4).filter(|px| px[3] != 0).count()
            };
            area.rows(width).map(visible).sum()
        };
        // Even pixels that are left, or transparent, take some bits.
        let cost = cost + area.pixels() / 8;
        Some(Self {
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

/// Visible pixels that differ from the ones to their left and above: about the bytes that a drawing
/// takes without loss. Stops counting over `limit`.
fn fresh_pixels(rgba: &[u8], width: usize, limit: usize) -> usize {
    let (pixels, _) = rgba.as_chunks::<4>();
    let mut count = 0;
    let mut above = &pixels[..0];
    for row in pixels.chunks_exact(width) {
        for (x, px) in row.iter().enumerate() {
            let same = x > 0 && row[x - 1] == *px || above.get(x) == Some(px);
            count += usize::from(px[3] != 0 && !same);
        }
        if count > limit {
            break;
        }
        above = row;
    }
    count
}

/// Whether an alpha plane is a mask, with at most one value between those of its ends.
fn few_values(alpha: &[u8]) -> bool {
    let mut between = alpha.iter().filter(|a| !matches!(a, 0 | 255));
    between
        .next()
        .is_none_or(|first| between.all(|a| a == first))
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
        let mut source = rgba.to_vec();
        for px in source.chunks_exact_mut(4).filter(|px| px[3] == 0) {
            px.fill(0);
        }
        let plan = |canvas: &mut Canvas| {
            let target = canvas.settle(&source, self.width, self.tolerance, duration_ms);
            let change = Change::between(&canvas.coded, &target, self.width)?;
            Some((change, target))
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
            && !best.0.opaque
        {
            let mut cleared = self.canvas.clone();
            cleared.debts = before;
            cleared.clear(last.area, self.width);
            let new = plan(&mut cleared);
            if new.as_ref().is_none_or(|new| new.0.cost < best.0.cost) {
                last.dispose = true;
                self.canvas = cleared;
                let Some(new) = new else {
                    return self.add_nothing(duration_ms);
                };
                best = new;
            }
        }
        let (change, target) = best;
        self.add(&change, &source, &target, duration_ms)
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

    /// Adds a frame that takes the canvas to `target`, with the colours of `source` for the pixels
    /// that it codes.
    fn add(
        &mut self,
        change: &Change,
        source: &[u8],
        target: &[u8],
        duration: u32,
    ) -> Result<(), Error> {
        if !self.config.lossless {
            return self.add_lossy(change, source, target, duration);
        }
        let area = change.area;
        let mut ways = self.ways(change, source, target);
        self.canvas.coded.copy_from_slice(target);
        // Both are worth a try, unless the pixels to leave are few or most of the drawing.
        if ways.len() > 1 {
            let limit = 3 * change.changed;
            if change.changed > area.pixels() / 4 * 3 {
                ways.pop();
            } else if fresh_pixels(&ways[0].rgba, area.width(), limit) > limit {
                ways.remove(0);
            }
        }
        self.wait(area, ways, duration)
    }

    /// What shows `target` in the area of a change without loss: all the pixels, and only those that
    /// change when the others can be left.
    fn ways(&self, change: &Change, source: &[u8], target: &[u8]) -> Vec<Pixels> {
        let rgba = change.area.crop(source, self.width);
        let changes = change.blend.then(|| {
            let mut rgba = rgba.clone();
            let pixels = change.area.rows(self.width).flat_map(|row| {
                let old = self.canvas.coded[row.clone()].chunks_exact(4);
                old.zip(target[row].chunks_exact(4))
            });
            for (px, (old, new)) in rgba.chunks_exact_mut(4).zip(pixels) {
                if old == new {
                    px.fill(0);
                }
            }
            Pixels { rgba, blend: true }
        });
        let all = Pixels { rgba, blend: false };
        [Some(all), changes].into_iter().flatten().collect()
    }

    /// [`add`](Self::add) for lossy animations.
    fn add_lossy(
        &mut self,
        change: &Change,
        source: &[u8],
        target: &[u8],
        duration: u32,
    ) -> Result<(), Error> {
        // Drawings, and changes of a few pixels, are often smaller without loss. Tried first when
        // they should be much smaller.
        let expected = self.rates.lossy * change.changed as f32;
        let limit = match 2.0 * expected.max(WORTH_WASHING) / self.rates.lossless {
            _ if expected == 0.0 => usize::MAX,
            limit => limit as usize,
        };
        let fresh = |way: &Pixels| fresh_pixels(&way.rgba, change.area.width(), limit);
        let ways = self.ways(change, source, target);
        let mut ways: Vec<_> = ways.into_iter().map(|way| (fresh(&way), way)).collect();
        ways.sort_by_key(|way| way.0);
        let simple = ways[0].0 as f32 * self.rates.lossless < WORTH_WASHING;
        let mut lossless = self.encode_lossless(change.area, &ways, expected * 0.5)?;
        let small = |image: &Image| (image.len() as f32) < expected * 0.75;
        let mut lossy = None;
        if !lossless.as_ref().is_some_and(|(_, image)| small(image)) {
            if !simple && expected > WORTH_WASHING {
                let (width, tolerance) = (self.width, self.tolerance);
                if let Some(wash) = Wash::find(&self.canvas, source, target, width, tolerance) {
                    return self.add_wash(&wash, source, duration);
                }
            }
            let blocks = change.area.whole_blocks(self.width, self.height);
            let mut pixels = Pixels {
                rgba: blocks.crop(source, self.width),
                blend: true,
            };
            let leave = |rgba| self.canvas.leave_blocks(rgba, target, blocks, self.width);
            let area = if change.blend && leave(&mut pixels.rgba) {
                blocks
            } else {
                pixels = Pixels {
                    rgba: change.area.crop(source, self.width),
                    blend: false,
                };
                change.area
            };
            let (image, colours) = self.encode_lossy(area, &pixels)?;
            self.rates.lossy = image.len() as f32 / change.changed as f32;
            if lossless.is_none() {
                lossless = self.encode_lossless(change.area, &ways, image.len() as f32)?;
            }
            lossless = lossless.filter(|(_, lossless)| lossless.len() < image.len());
            lossy = Some((area, pixels, image, colours));
        }
        let content = if let Some((way, mut image)) = lossless {
            let (area, pixels) = (change.area, &ways[way].1);
            if self.config.speed == SpeedPreset::Slow {
                let config = self.config.with_lossless(true);
                let (width, height) = (area.width() as u32, area.height() as u32);
                image = Image::encode(width, height, &pixels.rgba, &config, false)?;
            }
            self.canvas.draw(area, self.width, pixels, &pixels.rgba);
            (area, Content::encoded(pixels, image))
        } else if let Some((area, pixels, image, colours)) = lossy {
            self.canvas.draw(area, self.width, &pixels, &colours);
            (area, Content::encoded(&pixels, image))
        } else {
            return Ok(());
        };
        self.frames.push(Frame {
            area: content.0,
            duration,
            dispose: false,
            content: content.1,
        });
        Ok(())
    }

    /// Adds a frame with a wash.
    fn add_wash(&mut self, wash: &Wash, source: &[u8], duration: u32) -> Result<(), Error> {
        let blocks = Area::blocks(self.width, self.height);
        let steps = blocks.iter().zip(&wash.steps);
        let mut area: Option<Area> = None;
        let mut rgba = vec![0; source.len()];
        for (&block, step) in steps.clone().filter(|(_, step)| **step != Step::Leave) {
            area = Some(area.map_or(block, |area| area.union(block)));
            for row in block.rows(self.width) {
                match step {
                    Step::Wash => rgba[row].as_chunks_mut().0.fill(wash.layer),
                    _ => rgba[row.clone()].copy_from_slice(&source[row]),
                }
            }
        }
        let Some(area) = area else {
            return self.add_nothing(duration);
        };
        let pixels = Pixels {
            rgba: area.crop(&rgba, self.width),
            blend: true,
        };
        let image = if wash.steps.contains(&Step::Code) {
            let (image, colours) = self.encode_lossy(area, &pixels)?;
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
    /// [`fresh_pixels`], the fewest first. Gives the smallest and its number.
    fn encode_lossless(
        &mut self,
        area: Area,
        ways: &[(usize, Pixels)],
        limit: f32,
    ) -> Result<Option<(usize, Image)>, Error> {
        let quick = area.pixels() < SMALL && ways[0].0 < SIMPLE;
        let (tries, speed) = match self.config.speed {
            SpeedPreset::Fast => (1, SpeedPreset::Fast),
            SpeedPreset::Medium if !quick => (1, SpeedPreset::Fast),
            _ => (2, SpeedPreset::Medium),
        };
        let config = self.config.with_lossless(true).with_speed(speed);
        let limit = limit / self.rates.lossless;
        let mut best: Option<(usize, Image)> = None;
        for (index, (fresh, way)) in ways.iter().enumerate().take(tries) {
            if *fresh as f32 >= limit {
                break;
            }
            let (width, height) = (area.width() as u32, area.height() as u32);
            let image = Image::encode(width, height, &way.rgba, &config, false)?;
            self.rates.lossless = image.len() as f32 / (*fresh).max(1) as f32;
            if best.as_ref().is_none_or(|(_, b)| image.len() < b.len()) {
                best = Some((index, image));
            }
        }
        if best.is_none() && self.rates.lossless > DRAWING {
            // Tries again after a while.
            self.rates.lossless *= 0.95;
        }
        Ok(best)
    }

    /// Encodes a lossy image, and gives the colours that decoders get.
    fn encode_lossy(&mut self, area: Area, pixels: &Pixels) -> Result<(Image, Vec<u8>), Error> {
        let (width, height) = (area.width() as u32, area.height() as u32);
        let Config { speed, threads, .. } = self.config;
        let alpha: Vec<u8> = pixels.rgba.chunks_exact(4).map(|px| px[3]).collect();
        let alpha = if alpha.iter().all(|&a| a == 255) {
            None
        } else if few_values(&alpha) {
            let mut payload = vec![alpha::VP8L];
            payload.extend(vp8l::encode_mask(width, height, &alpha)?);
            Some(payload)
        } else {
            Some(alpha::encode(width, height, &alpha, speed, threads)?)
        };
        let config = vp8::Config::default()
            .with_quality(self.config.quality)
            .with_speed(speed)
            .with_threads(threads);
        let visible = fill_hidden(area.width(), &pixels.rgba);
        let (data, planes) = vp8::encode_shown(width, height, &visible, &config)?;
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
        if self.waiting >= BATCH_PIXELS {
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
