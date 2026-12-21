//! Animations: the `ANIM` and `ANMF` chunks (RFC 9649 §2.7.1.1).

use std::borrow::Cow;

use heifer_webp_dec::vp8::decode_with_threads;

use crate::still::{Config, Image, check_size, has_alpha};
use crate::vp8l::threads::{effective, map};
use crate::{Error, riff, vp8};

/// Longest time that a frame can last, in milliseconds.
const MAX_DURATION: u32 = (1 << 24) - 1;

/// Pixels of lossless frames to gather before encoding them together.
const BATCH_PIXELS: usize = 1 << 24;

/// Side of the blocks of lossy animations that are coded again or not.
const BLOCK: usize = 8;

/// See [`AnimationEncoder::margin`], against the usual error at that quality.
const MARGIN: f32 = 0.25;

/// Flags of the `ANMF` chunk.
const DISPOSE: u8 = 1;
const NO_BLEND: u8 = 2;

/// Encodes an animation as a WebP file, from pictures of the whole canvas pushed one at a time.
///
/// Only what changes from a picture to the next is coded. Lossless animations show the pictures
/// exactly, but do not keep the colours of fully transparent pixels.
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
    /// How much more squared error than the coding one a lossy animation may show.
    margin: f32,
}

/// What decoders have after the last frame. Fully transparent pixels are all zeros.
#[derive(Debug, Clone, Default)]
struct Canvas {
    /// The pictures that the pixels were coded from.
    coded: Vec<u8>,
    /// What decoders show. Empty for lossless animations, where it would be the same.
    shown: Vec<u8>,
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
    lossless: bool,
}

/// A rectangle of the canvas, not empty. `x` and `y` are even.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Area {
    x: usize,
    y: usize,
    right: usize,
    bottom: usize,
}

impl Area {
    fn width(self) -> usize {
        self.right - self.x
    }

    fn height(self) -> usize {
        self.bottom - self.y
    }

    /// The bytes of each row, in a canvas `width` pixels wide.
    fn rows(self, width: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
        (self.y..self.bottom).map(move |y| (y * width + self.x) * 4..(y * width + self.right) * 4)
    }

    fn pixels(self) -> usize {
        self.width() * self.height()
    }

    fn crop(self, canvas: &[u8], width: usize) -> Vec<u8> {
        self.rows(width)
            .flat_map(|row| &canvas[row])
            .copied()
            .collect()
    }
}

/// What a frame has to change.
struct Change {
    area: Area,
    /// Whether all the pixels that change become opaque: blending can then leave the others.
    blend: bool,
    /// About how many pixels have to be coded.
    cost: usize,
}

impl Change {
    /// Compares two canvases; none when they are the same.
    fn between(old: &[u8], new: &[u8], width: usize) -> Option<Self> {
        let mut area: Option<Area> = None;
        let mut changed = 0;
        let mut blend = true;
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
                    blend &= b[3] == 255;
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
        let cost = if blend {
            changed
        } else {
            let visible = |row: std::ops::Range<usize>| {
                new[row].chunks_exact(4).filter(|px| px[3] != 0).count()
            };
            area.rows(width).map(visible).sum()
        };
        Some(Self { area, blend, cost })
    }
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
            canvas: Canvas::default(),
            frames: Vec::new(),
            waiting: 0,
            margin: vp8::expected_error(config.quality) * MARGIN,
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
        if self.frames.is_empty() {
            self.canvas.coded = vec![0; source.len()];
            if !self.config.lossless {
                self.canvas.shown = self.canvas.coded.clone();
            }
            let area = Area {
                x: 0,
                y: 0,
                right: self.width,
                bottom: self.height,
            };
            return self.add(area, false, &source, &source, duration_ms);
        }

        let plan = |canvas: &Canvas| {
            let target = canvas.settle(&source, self.width, self.margin);
            let change = Change::between(&canvas.coded, &target, self.width)?;
            Some((change, target))
        };
        let last = self.frames.last_mut();
        let Some(mut best) = plan(&self.canvas) else {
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
            && !best.0.blend
        {
            let mut cleared = self.canvas.clone();
            cleared.clear(last.area, self.width);
            let new = plan(&cleared);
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
        self.add(change.area, change.blend, &source, &target, duration_ms)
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
            lossless: true,
        };
        self.add_pixels(area, vec![pixels], duration)
    }

    /// Adds a frame that takes the canvas to `target`, with the colours of `source` for the pixels
    /// that it codes.
    fn add(
        &mut self,
        area: Area,
        blend: bool,
        source: &[u8],
        target: &[u8],
        duration: u32,
    ) -> Result<(), Error> {
        let width = self.width;
        let replace = |lossless| Pixels {
            rgba: area.crop(source, width),
            blend: false,
            lossless,
        };
        // Leaves the pixels that do not change.
        let exact = || {
            let mut rgba = area.crop(source, width);
            let old = area.crop(&self.canvas.coded, width);
            let new = area.crop(target, width);
            let pixels = old.chunks_exact(4).zip(new.chunks_exact(4));
            for (px, (old, new)) in rgba.chunks_exact_mut(4).zip(pixels) {
                if old == new {
                    px[3] = 0;
                }
            }
            Pixels {
                rgba,
                blend: true,
                lossless: true,
            }
        };
        let mut ways = Vec::new();
        if self.config.lossless {
            ways.push(replace(true));
            if blend {
                ways.push(exact());
            }
        } else if !blend {
            ways.push(replace(false));
            ways.push(replace(true));
        } else {
            let exact = exact();
            // The same, by whole blocks of the frame: the mask takes fewer bits, and the image more.
            let mut blocks = area.crop(source, width);
            let row = area.width() * 4;
            let bands = blocks.chunks_mut(row * BLOCK);
            for (band, mask) in bands.zip(exact.rgba.chunks(row * BLOCK)) {
                for x in (0..row).step_by(BLOCK * 4) {
                    let columns = x..(x + BLOCK * 4).min(row);
                    let mut lines = mask.chunks_exact(row).map(|line| &line[columns.clone()]);
                    let kept = lines.all(|line| line.chunks_exact(4).all(|px| px[3] == 0));
                    if kept {
                        for line in band.chunks_exact_mut(row) {
                            for px in line[columns.clone()].chunks_exact_mut(4) {
                                px[3] = 0;
                            }
                        }
                    }
                }
            }
            // Translucent pixels that do not change must not be blended with themselves.
            for (px, mask) in blocks.chunks_exact_mut(4).zip(exact.rgba.chunks_exact(4)) {
                if px[3] != 255 {
                    px[3] = mask[3];
                }
            }
            ways.push(Pixels {
                rgba: blocks,
                blend: true,
                lossless: false,
            });
            ways.push(Pixels {
                rgba: exact.rgba.clone(),
                blend: true,
                lossless: false,
            });
            ways.push(exact);
        }
        for way in ways.iter_mut().filter(|way| way.lossless) {
            for px in way.rgba.chunks_exact_mut(4).filter(|px| px[3] == 0) {
                px.fill(0);
            }
        }
        if self.config.lossless {
            self.canvas.coded.copy_from_slice(target);
        }
        self.add_pixels(area, ways, duration)
    }

    fn add_pixels(&mut self, area: Area, ways: Vec<Pixels>, duration: u32) -> Result<(), Error> {
        self.waiting += area.pixels() * ways.len();
        self.frames.push(Frame {
            area,
            duration,
            dispose: false,
            content: Content::Waiting(ways),
        });
        // A lossy frame depends on what the previous one looks like.
        if !self.config.lossless || self.waiting >= BATCH_PIXELS {
            return self.encode_waiting();
        }
        Ok(())
    }

    fn encode_waiting(&mut self) -> Result<(), Error> {
        self.waiting = 0;
        let mut jobs = Vec::new();
        for (index, frame) in self.frames.iter().enumerate().rev() {
            let Content::Waiting(ways) = &frame.content else {
                break;
            };
            jobs.extend(ways.iter().map(|way| (index, frame.area, way)));
        }
        let threads = effective(self.config.threads);
        let together = threads.min(jobs.len());
        let config = self.config.with_threads(threads.div_ceil(together.max(1)));
        let results = map(jobs.len(), together, |i| {
            let (_, area, way) = &jobs[i];
            let config = config.with_lossless(way.lossless);
            Image::encode(
                area.width() as u32,
                area.height() as u32,
                &way.rgba,
                &config,
            )
        });
        let mut best: Vec<(usize, &Pixels, Image)> = Vec::new();
        for ((index, _, way), image) in jobs.into_iter().zip(results) {
            let image = image?;
            match best.last_mut() {
                Some(last) if last.0 == index => {
                    if image.len() < last.2.len() {
                        *last = (index, way, image);
                    }
                }
                _ => best.push((index, way, image)),
            }
        }
        let mut encoded = Vec::new();
        for (index, way, image) in best {
            if !self.config.lossless {
                let decoded;
                let colours = if way.lossless {
                    &way.rgba
                } else {
                    decoded = decode_with_threads(&image.data, u64::MAX, threads)
                        .map_err(|_| Error::Unsupported("undecodable frame"))?
                        .to_rgba_with_threads(threads);
                    &decoded
                };
                self.canvas
                    .draw(self.frames[index].area, self.width, way, colours);
            }
            let content = Content::Encoded {
                blend: way.blend,
                has_alpha: has_alpha(&way.rgba),
                image,
            };
            encoded.push((index, content));
        }
        for (index, content) in encoded {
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

impl Canvas {
    fn clear(&mut self, area: Area, width: usize) {
        for canvas in [&mut self.coded, &mut self.shown] {
            if !canvas.is_empty() {
                area.rows(width).for_each(|row| canvas[row].fill(0));
            }
        }
    }

    /// `source`, except where the canvas is still good enough: there, what it was coded from.
    fn settle<'s>(&self, source: &'s [u8], width: usize, margin: f32) -> Cow<'s, [u8]> {
        if self.shown.is_empty() {
            return source.into();
        }
        let mut target = source.to_vec();
        let height = source.len() / (width * 4);
        for y in (0..height).step_by(BLOCK) {
            for x in (0..width).step_by(BLOCK) {
                let block = Area {
                    x,
                    y,
                    right: (x + BLOCK).min(width),
                    bottom: (y + BLOCK).min(height),
                };
                // Compared with what is shown: many small changes in a row add up, and end up
                // over the margin. The coding error itself does not count, coding again would
                // give the same.
                let mut error = 0;
                let mut same_alpha = true;
                for row in block.rows(width) {
                    let [new, coded, shown] = [source, &self.coded[..], &self.shown[..]]
                        .map(|canvas| &canvas[row.clone()]);
                    if new == coded {
                        continue;
                    }
                    for ((new, coded), shown) in new
                        .chunks_exact(4)
                        .zip(coded.chunks_exact(4))
                        .zip(shown.chunks_exact(4))
                    {
                        same_alpha &= new[3] == coded[3];
                        for i in 0..3 {
                            let shown = i32::from(shown[i]);
                            error += (i32::from(new[i]) - shown).pow(2)
                                - (i32::from(coded[i]) - shown).pow(2);
                        }
                    }
                }
                let limit = margin * (block.width() * block.height() * 3) as f32;
                if same_alpha && error as f32 <= limit {
                    for row in block.rows(width) {
                        target[row.clone()].copy_from_slice(&self.coded[row]);
                    }
                }
            }
        }
        target.into()
    }

    /// Shows a frame, whose decoded pixels are `colours` with the alpha of `way`.
    fn draw(&mut self, area: Area, width: usize, way: &Pixels, colours: &[u8]) {
        let line = area.width() * 4;
        let lines = way.rgba.chunks_exact(line).zip(colours.chunks_exact(line));
        for (row, (source, colours)) in area.rows(width).zip(lines) {
            let pixels = self.coded[row.clone()]
                .chunks_exact_mut(4)
                .zip(self.shown[row].chunks_exact_mut(4))
                .zip(source.chunks_exact(4).zip(colours.chunks_exact(4)));
            for ((coded, shown), (source, colour)) in pixels {
                if source[3] != 0 {
                    coded.copy_from_slice(source);
                    shown[..3].copy_from_slice(&colour[..3]);
                    shown[3] = source[3];
                } else if !way.blend {
                    coded.fill(0);
                    shown.fill(0);
                }
            }
        }
    }
}
