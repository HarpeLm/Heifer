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

/// How long, in milliseconds, a change just within the tolerance may be missing.
const PATIENCE: f32 = 80.0;

/// Excess of a block, over which it is coded again with a neighbour that has to be.
const SOON: f32 = 0.35;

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
}

/// What decoders have after the last frame. Fully transparent pixels are all zeros.
#[derive(Debug, Clone, Default)]
struct Canvas {
    /// The pictures that the pixels were coded from.
    coded: Vec<u8>,
    /// What decoders show. Empty for lossless animations, where it would be the same.
    shown: Vec<u8>,
    /// For each block of a lossy animation, how visible the changes that it does not show were, for
    /// how long: see [`Canvas::settle`].
    debts: Vec<f32>,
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

/// Makes the 8×8 blocks of a frame transparent where all the pixels of `exact` are. Whole blocks
/// take more bits than the pixels that change, but their mask fewer.
fn leave_blocks(rgba: &mut [u8], exact: &[u8], width: usize) {
    let row = width * 4;
    for (band, exact) in rgba.chunks_mut(row * BLOCK).zip(exact.chunks(row * BLOCK)) {
        for x in (0..row).step_by(BLOCK * 4) {
            let columns = x..(x + BLOCK * 4).min(row);
            let pixels =
                |line: &'_ [u8]| line[columns.clone()].chunks_exact(4).all(|px| px[3] == 0);
            let left = exact.chunks_exact(row).all(pixels);
            for (line, exact) in band.chunks_exact_mut(row).zip(exact.chunks_exact(row)) {
                let pixels = line[columns.clone()].chunks_exact_mut(4);
                for (px, exact) in pixels.zip(exact[columns.clone()].chunks_exact(4)) {
                    // Translucent pixels must not be blended with themselves.
                    if left || px[3] != 255 {
                        px[3] = exact[3];
                    }
                }
            }
        }
    }
}

/// Visible pixels that differ from the ones to their left and above: about the bytes that a drawing
/// takes without loss.
fn fresh_pixels(rgba: &[u8], width: usize) -> usize {
    let (pixels, _) = rgba.as_chunks::<4>();
    let mut count = 0;
    let mut above = &pixels[..0];
    for row in pixels.chunks_exact(width) {
        for (x, px) in row.iter().enumerate() {
            let same = x > 0 && row[x - 1] == *px || above.get(x) == Some(px);
            count += usize::from(px[3] != 0 && !same);
        }
        above = row;
    }
    count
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
            tolerance: (1.0 + vp8::quantizer_step(config.quality) / 5.0).min(10.0),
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
        let area = change.area;
        let all = Pixels {
            rgba: area.crop(source, self.width),
            blend: false,
        };
        // Leaves all the pixels that do not change.
        let exact = change.blend.then(|| {
            let mut rgba = all.rgba.clone();
            let old = area
                .rows(self.width)
                .flat_map(|row| self.canvas.coded[row].chunks_exact(4));
            let new = area
                .rows(self.width)
                .flat_map(|row| target[row].chunks_exact(4));
            for (px, (old, new)) in rgba.chunks_exact_mut(4).zip(old.zip(new)) {
                if old == new {
                    px.fill(0);
                }
            }
            Pixels { rgba, blend: true }
        });
        if self.config.lossless {
            self.canvas.coded.copy_from_slice(target);
            // Both are worth a try, unless the pixels to leave are few or most of the drawing.
            let ways = match exact {
                Some(_) if change.changed > area.pixels() / 4 * 3 => vec![all],
                Some(exact) if fresh_pixels(&all.rgba, area.width()) > 3 * change.changed => {
                    vec![exact]
                }
                exact => [Some(all), exact].into_iter().flatten().collect(),
            };
            return self.wait(area, ways, duration);
        }

        let (width, height) = (area.width() as u32, area.height() as u32);
        let mut coded = Pixels {
            rgba: all.rgba.clone(),
            blend: change.blend,
        };
        if let Some(exact) = &exact {
            leave_blocks(&mut coded.rgba, &exact.rgba, area.width());
        }
        let mut image = Image::encode(width, height, &coded.rgba, &self.config, false)?;
        // Drawings, and changes of a few pixels, are often smaller without loss.
        let config = self.config.with_lossless(true);
        let mut pixels = &coded;
        for way in [exact.as_ref(), Some(&all)].into_iter().flatten() {
            if fresh_pixels(&way.rgba, area.width()) < image.len() * 3 / 2 {
                let lossless = Image::encode(width, height, &way.rgba, &config, false)?;
                if lossless.len() < image.len() {
                    image = lossless;
                    pixels = way;
                }
            }
        }
        if image.lossless {
            self.canvas.draw(area, self.width, pixels, &pixels.rgba);
        } else {
            let threads = self.config.threads;
            let decoded = decode_with_threads(&image.data, u64::MAX, threads)
                .map_err(|_| Error::Unsupported("a frame that cannot be decoded"))?;
            let colours = decoded.to_rgba_with_threads(threads);
            self.canvas.draw(area, self.width, pixels, &colours);
        }
        self.frames.push(Frame {
            area,
            duration,
            dispose: false,
            content: Content::encoded(pixels, image),
        });
        Ok(())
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

impl Canvas {
    fn clear(&mut self, area: Area, width: usize) {
        for canvas in [&mut self.coded, &mut self.shown] {
            if !canvas.is_empty() {
                area.rows(width).for_each(|row| canvas[row].fill(0));
            }
        }
    }

    /// `source`, except in the blocks where the canvas is still good enough: there, what it was
    /// coded from.
    ///
    /// A change waits until it is too visible, or until it has been missing for too long given how
    /// visible it is, so that slow changes and faint trails do not stay. The picture is to be shown
    /// for `duration` milliseconds.
    fn settle<'s>(
        &mut self,
        source: &'s [u8],
        width: usize,
        tolerance: f32,
        duration: u32,
    ) -> Cow<'s, [u8]> {
        if self.shown.is_empty() {
            return source.into();
        }
        let height = source.len() / (width * 4);
        let (cols, rows) = (width.div_ceil(BLOCK), height.div_ceil(BLOCK));
        let block = |index: usize| {
            let (x, y) = (index % cols * BLOCK, index / cols * BLOCK);
            Area {
                x,
                y,
                right: (x + BLOCK).min(width),
                bottom: (y + BLOCK).min(height),
            }
        };
        let mut debts = std::mem::take(&mut self.debts);
        debts.resize(cols * rows, 0.0);
        let mut excess = vec![0.0; cols * rows];
        for (index, (excess, debt)) in excess.iter_mut().zip(&mut debts).enumerate() {
            let missing = self.missing(source, block(index), width, tolerance);
            *debt = if missing.0 == 0.0 {
                0.0
            } else {
                *debt + missing.1 * duration as f32
            };
            *excess = missing.0.max(*debt / PATIENCE);
        }
        // Around a block to code again, those that will soon be too: together they take fewer bits.
        let mut again = vec![false; excess.len()];
        let mut next: Vec<usize> = (0..excess.len()).filter(|&i| excess[i] > 1.0).collect();
        while let Some(index) = next.pop() {
            again[index] = true;
            excess[index] = 0.0;
            debts[index] = 0.0;
            let (col, row) = (index % cols, index / cols);
            let across = (row.saturating_sub(1)..(row + 2).min(rows)).flat_map(|row| {
                (col.saturating_sub(1)..(col + 2).min(cols)).map(move |col| (row, col))
            });
            for (row, col) in across {
                if excess[row * cols + col] > SOON {
                    excess[row * cols + col] = 0.0;
                    next.push(row * cols + col);
                }
            }
        }
        self.debts = debts;
        let mut target = source.to_vec();
        for index in (0..again.len()).filter(|&index| !again[index]) {
            for row in block(index).rows(width) {
                target[row.clone()].copy_from_slice(&self.coded[row]);
            }
        }
        target.into()
    }

    /// How visible it is that a block does not show the changes since it was coded, over what is
    /// acceptable for a moment. Then the part of it which is not noise.
    fn missing(&self, source: &[u8], block: Area, width: usize, tolerance: f32) -> (f32, f32) {
        // Compared with the picture that the block was coded from, not with the previous one: small
        // changes in a row add up.
        let (mut coding, mut change, mut peaks, mut total) = (0.0, 0.0, 0.0, 0.0);
        // Sums of the changes in 4×4 squares, where noise cancels out.
        let mut sums = [[0.0f32; 3]; 4];
        for (y, row) in block.rows(width).enumerate() {
            let [new, coded, shown] =
                [source, &self.coded[..], &self.shown[..]].map(|canvas| &canvas[row.clone()]);
            if new == coded {
                continue;
            }
            let pixels = new.chunks_exact(4).zip(coded.chunks_exact(4));
            for (x, ((new, coded), shown)) in pixels.zip(shown.chunks_exact(4)).enumerate() {
                if new[3] != coded[3] {
                    return (f32::INFINITY, 0.0);
                }
                for i in 0..3 {
                    let [new, coded, shown] = [new[i], coded[i], shown[i]].map(f32::from);
                    sums[y / 4 * 2 + x / 4][i] += new - coded;
                    coding += (coded - shown).powi(2);
                    change += (new - coded).powi(2);
                    total += (new - shown).powi(2);
                    peaks += (new - coded).powi(4);
                }
            }
        }
        // Changes hide in the coding error, and small details stand out more than their share of
        // the squared error.
        let samples = (block.pixels() * 3) as f32;
        let limit = tolerance.powi(2) * samples + coding / 4.0;
        let excess = (change / limit)
            .max((total - coding) / limit / 2.0)
            .max(peaks / (4.0 * tolerance.powi(4) * samples));
        let steady: f32 = sums
            .as_flattened()
            .iter()
            .map(|sum| sum.powi(2) / 16.0)
            .sum();
        (excess, steady / limit)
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
