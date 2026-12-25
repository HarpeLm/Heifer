//! Decoding of images.

use crate::chunks::{Chunks, Joined};
use crate::expand::Format;
use crate::parallel::threads;
use crate::rows::{Pass, Rows};
use crate::wave;
use heifer_deflate::Inflate;
use std::ops::Range;
use std::sync::mpsc;

use crate::{
    AnimationInfo, ColorType, Error, Image, ImageInfo, Options, Sample, SampleData, Samples,
};

/// The first pixel and the steps between pixels of each pass of an interlaced image.
const PASSES: [[u32; 4]; 7] = [
    [0, 0, 8, 8],
    [4, 0, 8, 8],
    [0, 4, 4, 8],
    [2, 0, 4, 4],
    [0, 2, 2, 4],
    [1, 0, 2, 2],
    [0, 1, 1, 2],
];

/// The furthest that Deflate data copy from.
const HISTORY: usize = 1 << 15;

/// The least decompressed data for a second thread: 0.8 of the time from here on, but up to 1.3
/// times as much for smaller images.
const SHARED: u64 = 9 << 18;
/// The buffers of two threads: one for each, and one between them.
const BUFFERS: usize = 3;

/// What a file says before its pixels.
pub(crate) struct Png<'a> {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) interlaced: bool,
    pub(crate) format: Format,
    pub(crate) animation: Option<AnimationInfo>,
    /// The chunks after the header.
    pub(crate) chunks: Chunks<'a>,
    /// The chunks from the image data on.
    image: Chunks<'a>,
}

impl<'a> Png<'a> {
    pub(crate) fn new(file: &'a [u8]) -> Result<Self, Error> {
        let mut png = Self::header(file)?;
        let palette = png.format.color == ColorType::Palette;
        let mut colours: Option<Vec<[u8; 4]>> = None;
        let mut chunks = png.chunks.clone();
        loop {
            png.image = chunks.clone();
            let chunk = chunks.next().ok_or(Error::UnexpectedEof)?;
            match &chunk.name {
                b"IDAT" => break,
                b"PLTE" => {
                    chunk.check()?;
                    let (entries, rest) = chunk.data.as_chunks::<3>();
                    // In the other images, it is only a suggestion.
                    if palette {
                        if colours.is_some()
                            || !rest.is_empty()
                            || !(1..=256).contains(&entries.len())
                        {
                            return Err(Error::Corrupt("palette"));
                        }
                        let entries = entries.iter().take(1 << png.format.depth);
                        colours = Some(entries.map(|&[r, g, b]| [r, g, b, 255]).collect());
                    }
                }
                b"tRNS" if !png.format.has_alpha && chunk.check().is_ok() => {
                    png.format.has_alpha = png.format.transparency(chunk.data, &mut colours);
                }
                b"acTL" if png.animation.is_none() && chunk.check().is_ok() => {
                    png.animation = animation_info(chunk.data);
                }
                b"IEND" => return Err(Error::Corrupt("no image data")),
                _ if chunk.is_ancillary() => {}
                _ => return Err(Error::Corrupt("unknown critical chunk")),
            }
        }
        png.format.table = match (png.format.color, png.format.key, png.format.depth) {
            (ColorType::Palette, ..) => {
                let colours = colours.ok_or(Error::Corrupt("no palette"))?;
                // Indices out of the palette are black, as with libpng.
                let mut table = Box::new([[0, 0, 0, 255]; 256]);
                table[..colours.len()].copy_from_slice(&colours);
                Some(table)
            }
            (ColorType::Gray, key, depth @ 1..8) | (ColorType::Gray, key @ Some(_), depth @ 8) => {
                let mut table = Box::new([[0; 4]; 256]);
                let highest = 255 >> (8 - depth);
                for (index, colour) in (0..=highest).zip(table.iter_mut()) {
                    let gray = index * (255 / highest);
                    let opaque = key != Some([index.into(); 3]);
                    *colour = [gray, gray, gray, if opaque { 255 } else { 0 }];
                }
                Some(table)
            }
            _ => None,
        };
        Ok(png)
    }

    /// Reads the header alone.
    pub(crate) fn header(file: &'a [u8]) -> Result<Self, Error> {
        let mut chunks = Chunks::new(file)?;
        let header = chunks.next().ok_or(Error::UnexpectedEof)?;
        if header.name != *b"IHDR" {
            return Err(Error::Corrupt("no header"));
        }
        header.check()?;
        let &[
            a,
            b,
            c,
            d,
            e,
            f,
            g,
            h,
            depth,
            color,
            0,
            0,
            interlaced @ (0 | 1),
        ] = header.data
        else {
            return Err(Error::Corrupt("header"));
        };
        let (width, height) = (
            u32::from_be_bytes([a, b, c, d]),
            u32::from_be_bytes([e, f, g, h]),
        );
        if !(1..1 << 31).contains(&width) || !(1..1 << 31).contains(&height) {
            return Err(Error::Corrupt("size"));
        }
        let color = match (color, depth) {
            (0, 1 | 2 | 4 | 8 | 16) => ColorType::Gray,
            (2, 8 | 16) => ColorType::Rgb,
            (3, 1 | 2 | 4 | 8) => ColorType::Palette,
            (4, 8 | 16) => ColorType::GrayAlpha,
            (6, 8 | 16) => ColorType::Rgba,
            _ => return Err(Error::Corrupt("colour type")),
        };
        Ok(Self {
            width,
            height,
            interlaced: interlaced == 1,
            format: Format {
                color,
                depth,
                table: None,
                key: None,
                has_alpha: matches!(color, ColorType::GrayAlpha | ColorType::Rgba),
            },
            animation: None,
            image: chunks.clone(),
            chunks,
        })
    }

    /// The same without the chunks, to keep it with a file that it does not borrow.
    pub(crate) fn detach(self) -> Png<'static> {
        Png {
            width: self.width,
            height: self.height,
            interlaced: self.interlaced,
            format: self.format,
            animation: self.animation,
            chunks: Chunks::last(&[], 0),
            image: Chunks::last(&[], 0),
        }
    }

    /// Checks the size of an image of `channels` samples of `S`, for which `more` bytes of memory
    /// are needed too.
    pub(crate) fn check_limits<S>(
        &self,
        channels: usize,
        more: u64,
        options: &Options,
    ) -> Result<(), Error> {
        let pixels = u64::from(self.width) * u64::from(self.height);
        // Every image may need a row of samples too, and two in file form.
        let samples = pixels + u64::from(self.width);
        let memory = samples
            .saturating_mul((channels * size_of::<S>()) as u64)
            .saturating_add(self.buffer_bytes(self.width, self.height))
            .saturating_add(2 * self.row_bytes(self.width))
            .saturating_add(more);
        if pixels > options.max_pixels || memory > options.max_alloc.min(isize::MAX as u64) {
            return Err(Error::Limits);
        }
        Ok(())
    }

    /// The size of a row, without its filter.
    fn row_bytes(&self, width: u32) -> u64 {
        (u64::from(width) * u64::from(self.format.bits())).div_ceil(8)
    }

    /// The size of the decompressed data of an image.
    fn filtered_bytes(&self, width: u32, height: u32) -> u64 {
        self.passes(width, height)
            .map(|(_, width, height)| u64::from(height).saturating_mul(1 + self.row_bytes(width)))
            .fold(0, u64::saturating_add)
    }

    /// The size of the pieces in which these data are decompressed: whole rows, if there is one
    /// pass, and as many as go together.
    fn piece_bytes(&self, width: u32) -> u64 {
        let rows = wave::ROWS as u64 * (1 + self.row_bytes(width));
        // Small enough to stay in the second-level cache.
        rows * (1u64 << 17).div_ceil(rows)
    }

    /// The size of a piece, with what is kept of the one before: the history, or the rows of an
    /// interlaced image that were not taken.
    fn buffer_bytes(&self, width: u32, height: u32) -> u64 {
        let rows = wave::ROWS as u64 * (1 + self.row_bytes(width));
        let kept = rows.max(HISTORY as u64);
        self.filtered_bytes(width, height)
            .min(kept + self.piece_bytes(width))
    }

    /// The passes that have pixels: their place among `PASSES`, their width and their height.
    fn passes(&self, width: u32, height: u32) -> impl Iterator<Item = ([u32; 4], u32, u32)> {
        let passes = if self.interlaced {
            &PASSES[..]
        } else {
            &[[0, 0, 1, 1]]
        };
        passes.iter().filter_map(move |&pass| {
            let [x, y, across, down] = pass;
            let width = width.saturating_sub(x).div_ceil(across);
            let height = height.saturating_sub(y).div_ceil(down);
            (width > 0 && height > 0).then_some((pass, width, height))
        })
    }

    /// Decodes an image of the size of this one or smaller, whose limits were checked, to
    /// `channels` samples per pixel.
    pub(crate) fn pixels<S: Sample>(
        &self,
        width: u32,
        height: u32,
        joined: &Joined<'_>,
        channels: usize,
    ) -> Result<Vec<S>, Error> {
        self.pixels_shared(width, height, joined, channels, false)
    }

    /// The same, with a second thread if the image is `shared`: it must have one pass.
    fn pixels_shared<S: Sample>(
        &self,
        width: u32,
        height: u32,
        joined: &Joined<'_>,
        channels: usize,
        shared: bool,
    ) -> Result<Vec<S>, Error> {
        let size = self.filtered_bytes(width, height);
        // Deflate makes at most 258 bytes of 2 bits: a small file does not get much memory.
        if size > joined.data.len() as u64 * 1032 {
            return Err(joined.error());
        }
        // The rows in the file may take more memory than the samples: 32 bits may not be enough.
        let mut left = usize::try_from(size).map_err(|_| Error::Limits)?;
        // Unlike TIFF, PNG has no Deflate data without this header.
        let header = joined.data.first_chunk::<2>().ok_or(joined.error())?;
        if header[0] & 15 != 8
            || header[0] >> 4 > 7
            || header[1] & 32 != 0
            || u16::from_be_bytes(*header) % 31 != 0
        {
            return Err(Error::Corrupt("image data"));
        }
        let stride = width as usize * channels;
        let mut out = vec![S::default(); height as usize * stride];
        let passes = self
            .passes(width, height)
            .map(|(place, width, height)| Pass {
                place,
                width: width as usize,
                height: height as usize,
                bytes: self.row_bytes(width) as usize,
            });
        let rows = Rows::new(&self.format, channels, &mut out, stride, passes);

        let buffer = self.buffer_bytes(width, height) as usize;
        let piece = self.piece_bytes(width).min(size) as usize;
        let mut stream = Inflate::new(&joined.data);
        // Decompresses the next piece after what is before `at`, and gives its end.
        let next = |buffer: &mut [u8], at: usize| {
            let end = at + piece.min(left);
            left -= end - at;
            let filled = stream.fill(&mut buffer[..end], at);
            if filled == Ok(end) {
                Ok((end, left == 0))
            } else {
                Err(joined.error())
            }
        };
        if shared {
            in_two_threads(next, buffer, rows)?;
        } else {
            in_one_thread(next, buffer, rows)?;
        }
        stream.finish().map_err(|_| joined.error())?;
        Ok(out)
    }

    /// Decodes the still image.
    fn image<S: Sample>(mut self, channels: usize, options: &Options) -> Result<Vec<S>, Error> {
        let parts = self.image.parts(b"IDAT", Ok)?;
        let memory = parts.memory();
        self.check_limits::<S>(channels, memory, options)?;
        // Smaller images take less time than the threads need to pass them on.
        let size = self.filtered_bytes(self.width, self.height);
        let shared = !self.interlaced
            && size >= SHARED.max(2 * self.piece_bytes(self.width))
            && threads(options.max_threads, 2, usize::MAX) == 2
            && {
                let more = (BUFFERS as u64 - 1) * self.buffer_bytes(self.width, self.height);
                self.check_limits::<S>(channels, memory + more, options)
                    .is_ok()
            };
        self.pixels_shared(self.width, self.height, &parts.join(), channels, shared)
    }
}

/// Fills `rows` with the pieces that `next` puts in a buffer, after the 32 KB before them. It gets
/// where to put a piece, and gives its end and whether it is the last one.
fn in_one_thread<S: Sample>(
    mut next: impl FnMut(&mut [u8], usize) -> Result<(usize, bool), Error>,
    buffer: usize,
    mut rows: Rows<'_, S, impl Iterator<Item = Pass>>,
) -> Result<(), Error> {
    let mut buffer = vec![0; buffer];
    // The start of the rows that are not done, and the end of the data.
    let (mut done, mut end) = (0, 0);
    loop {
        let last;
        (end, last) = next(&mut buffer, end)?;
        done += rows.take(&buffer[done..end], last)?;
        if last {
            return Ok(());
        }
        let start = done.min(end.saturating_sub(HISTORY));
        buffer.copy_within(start..end, 0);
        (done, end) = (done - start, end - start);
    }
}

/// A buffer, and the place of a piece in it.
type Piece = (Vec<u8>, Range<usize>);

/// The same for pieces of whole rows, while a second thread fills `rows`.
fn in_two_threads<S: Sample>(
    next: impl FnMut(&mut [u8], usize) -> Result<(usize, bool), Error>,
    buffer: usize,
    mut rows: Rows<'_, S, impl Iterator<Item = Pass> + Send>,
) -> Result<(), Error> {
    std::thread::scope(|scope| {
        let (filled, pieces) = mpsc::sync_channel::<Piece>(BUFFERS - 2);
        let (done, free) = mpsc::channel();
        let filler = scope.spawn(move || {
            for (buffer, piece) in pieces {
                rows.take(&buffer[piece], true)?;
                // Nobody waits for the last buffers.
                let _ = done.send(buffer);
            }
            Ok(())
        });
        let result = send_pieces(next, buffer, filled, free);
        let filler = filler.join();
        // Its error is about pieces before the one that `result` may be about.
        filler
            .unwrap_or(Err(Error::Corrupt("a thread stopped")))
            .and(result)
    })
}

/// Sends the pieces that `next` puts in buffers to the thread that gives these back.
fn send_pieces(
    mut next: impl FnMut(&mut [u8], usize) -> Result<(usize, bool), Error>,
    buffer: usize,
    filled: mpsc::SyncSender<Piece>,
    free: mpsc::Receiver<Vec<u8>>,
) -> Result<(), Error> {
    let mut unused = BUFFERS - 1;
    let mut current = vec![0; buffer];
    let mut at = 0;
    loop {
        let (end, last) = next(&mut current, at)?;
        if last {
            let _ = filled.send((current, at..end));
            return Ok(());
        }
        let mut other = if unused > 0 {
            unused -= 1;
            vec![0; buffer]
        } else if let Ok(buffer) = free.recv() {
            buffer
        } else {
            // The other thread stopped at an error, which it gives.
            return Ok(());
        };
        other[..HISTORY].copy_from_slice(&current[end - HISTORY..end]);
        if filled.send((current, at..end)).is_err() {
            return Ok(());
        }
        (current, at) = (other, HISTORY);
    }
}

impl Format {
    /// Reads a `tRNS` chunk, and tells whether it is valid.
    fn transparency(&mut self, data: &[u8], palette: &mut Option<Vec<[u8; 4]>>) -> bool {
        // The other bits have no meaning.
        let mask = u16::MAX >> (16 - self.depth);
        let sample = |bytes: &[u8; 2]| u16::from_be_bytes(*bytes) & mask;
        match (self.color, data.as_chunks::<2>(), palette) {
            (ColorType::Gray, ([gray], []), _) => self.key = Some([sample(gray); 3]),
            (ColorType::Rgb, ([r, g, b], []), _) => self.key = Some([r, g, b].map(sample)),
            (ColorType::Palette, _, Some(palette)) if (1..=palette.len()).contains(&data.len()) => {
                for (colour, alpha) in palette.iter_mut().zip(data) {
                    colour[3] = *alpha;
                }
            }
            _ => return false,
        }
        true
    }
}

/// Reads an `acTL` chunk.
fn animation_info(data: &[u8]) -> Option<AnimationInfo> {
    let ([frames, plays], []) = data.as_chunks::<4>() else {
        return None;
    };
    let [frames, plays] = [frames, plays].map(|bytes| u32::from_be_bytes(*bytes));
    let valid = (1..1 << 31).contains(&frames) && plays < 1 << 31;
    valid.then_some(AnimationInfo { frames, plays })
}

pub(crate) fn read_info(data: &[u8]) -> Result<ImageInfo, Error> {
    let png = Png::new(data)?;
    Ok(ImageInfo {
        width: png.width,
        height: png.height,
        bit_depth: png.format.depth,
        color_type: png.format.color,
        has_alpha: png.format.has_alpha,
        interlaced: png.interlaced,
        animation: png.animation,
    })
}

pub(crate) fn decode<S: Sample>(data: &[u8], options: &Options) -> Result<Image<S>, Error> {
    let png = Png::new(data)?;
    let (width, height) = (png.width, png.height);
    let (depth, has_alpha) = (S::depth(png.format.depth.max(8)), png.format.has_alpha);
    let data = png.image(4, options)?;
    Ok(Image::new(width, height, depth, has_alpha, data))
}

pub(crate) fn decode_samples(data: &[u8], options: &Options) -> Result<Samples, Error> {
    let png = Png::new(data)?;
    let (width, height, channels) = (png.width, png.height, png.format.channels());
    let data = if png.format.depth == 16 {
        SampleData::U16(png.image(channels, options)?)
    } else {
        SampleData::U8(png.image(channels, options)?)
    };
    Ok(Samples::new(width, height, channels as u8, data))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::chunks::tests::file;

    pub(crate) fn header(width: u32, height: u32, depth: u8, color: u8, interlaced: u8) -> Vec<u8> {
        let mut header = [width.to_be_bytes(), height.to_be_bytes()].concat();
        header.extend([depth, color, 0, 0, interlaced]);
        header
    }

    pub(crate) fn zlib(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        heifer_deflate::encode(data, &mut out);
        out
    }

    /// A file with these chunks before its image.
    fn image(header: &[u8], more: &[(&[u8; 4], &[u8])], filtered: &[u8]) -> Vec<u8> {
        let data = zlib(filtered);
        let start: [(&[u8; 4], &[u8]); 1] = [(b"IHDR", header)];
        file(&[&start, more, &[(b"IDAT", &data), (b"IEND", b"")]].concat())
    }

    fn rgba(file: &[u8]) -> Vec<u8> {
        crate::decode_rgba8(file).unwrap().data
    }

    #[test]
    fn colour_types() {
        let samples = |file: &[u8]| {
            let samples = crate::decode_samples(file).unwrap();
            let data = match samples.data {
                SampleData::U8(data) => data.into_iter().map(u16::from).collect(),
                SampleData::U16(data) => data,
            };
            (samples.channels, data)
        };
        let gray = image(&header(3, 1, 2, 0, 0), &[], &[0, 0b0110_1100]);
        assert_eq!(rgba(&gray)[..8], [85, 85, 85, 255, 170, 170, 170, 255]);
        assert_eq!(samples(&gray), (1, vec![85, 170, 255]));
        let gray16 = image(&header(2, 1, 16, 0, 0), &[], &[0, 1, 2, 0x80, 0x80]);
        assert_eq!(rgba(&gray16), [1, 1, 1, 255, 128, 128, 128, 255]);
        assert_eq!(samples(&gray16), (1, vec![0x102, 0x8080]));
        let gray_alpha = image(&header(1, 1, 8, 4, 0), &[], &[0, 7, 9]);
        assert_eq!(rgba(&gray_alpha), [7, 7, 7, 9]);
        assert_eq!(samples(&gray_alpha), (2, vec![7, 9]));
        let rgb = image(&header(1, 2, 8, 2, 0), &[], &[0, 1, 2, 3, 2, 1, 1, 255]);
        assert_eq!(rgba(&rgb), [1, 2, 3, 255, 2, 3, 2, 255]);
        assert_eq!(samples(&rgb), (3, vec![1, 2, 3, 2, 3, 2]));
        let rgba16 = image(
            &header(1, 1, 16, 6, 0),
            &[],
            &[0, 0, 1, 0, 200, 255, 255, 1, 0],
        );
        assert_eq!(rgba(&rgba16), [0, 1, 255, 1]);
        assert_eq!(samples(&rgba16), (4, vec![1, 200, 65535, 256]));
        let image16 = crate::decode_with_options::<u16>(&rgba16, &Options::default()).unwrap();
        assert_eq!((image16.bit_depth, image16.has_alpha), (16, true));
        assert_eq!(image16.data, [1, 200, 65535, 256]);
        let palette = image(
            &header(4, 1, 2, 3, 0),
            &[(b"PLTE", &[1, 2, 3, 4, 5, 6]), (b"tRNS", &[9])],
            &[0, 0b0001_1000],
        );
        let expected = [1, 2, 3, 9, 4, 5, 6, 255, 0, 0, 0, 255, 1, 2, 3, 9];
        assert_eq!(rgba(&palette), expected);
        assert_eq!(samples(&palette), (4, expected.map(u16::from).to_vec()));
    }

    #[test]
    fn two_threads_give_the_same() {
        let size = 1 + 3 * 1000;
        let filtered: Vec<u8> = (0..900 * size)
            .map(|i| match i % size {
                0 => (i / size % 5) as u8,
                x => (x * x / 700 + i / size) as u8,
            })
            .collect();
        assert!(filtered.len() as u64 > SHARED);
        let decode = |filtered: &[u8], max_threads, max_alloc| {
            let options = Options {
                max_threads,
                max_alloc,
                ..Options::default()
            };
            let file = image(&header(1000, 900, 8, 2, 0), &[], filtered);
            crate::decode_with_options::<u8>(&file, &options).map(|image| image.data)
        };
        let expected = decode(&filtered, 1, 1 << 30).unwrap();
        assert!(decode(&filtered, 2, 1 << 30).unwrap() == expected);
        // One buffer fits, but not three.
        let tight = 1000 * 900 * 4 + 300_000;
        assert!(decode(&filtered, 2, tight).unwrap() == expected);
        for row in [1, 60, 899] {
            let mut damaged = filtered.clone();
            damaged[row * size] = 5;
            // Of two errors, the first one counts.
            for length in [row * size + 1, 700 * size, 899 * size, 900 * size] {
                let damaged = &damaged[..length];
                let results = [1, 2].map(|threads| decode(damaged, threads, 1 << 30));
                assert!(results[0].is_err() && results[0] == results[1], "{row}");
            }
        }
    }

    #[test]
    fn transparent_colours() {
        // The high bits of the colour do not count.
        let gray = image(&header(8, 1, 1, 0, 0), &[(b"tRNS", &[255, 1])], &[0, 0x80]);
        assert_eq!(rgba(&gray)[..8], [255, 255, 255, 0, 0, 0, 0, 255]);
        assert!(crate::read_info(&gray).unwrap().has_alpha);
        let trns: &[(&[u8; 4], &[u8])] = &[(b"tRNS", &[0, 1, 0, 2, 0, 3])];
        let rgb = image(&header(2, 1, 8, 2, 0), trns, &[0, 1, 2, 3, 1, 2, 4]);
        assert_eq!(rgba(&rgb), [1, 2, 3, 0, 1, 2, 4, 255]);
        // Compared before the samples lose their low bits.
        let rgb = image(
            &header(2, 1, 16, 2, 0),
            trns,
            &[0, 0, 1, 0, 2, 0, 3, 0, 1, 0, 2, 0, 4],
        );
        assert_eq!(rgba(&rgb), [0, 0, 0, 0, 0, 0, 0, 255]);

        // Chunks that are left out.
        let palette: (&[u8; 4], &[u8]) = (b"PLTE", &[1, 2, 3]);
        for (color, more) in [
            (3, vec![palette, (b"tRNS", &[1, 2][..])]),
            (3, vec![palette, (b"tRNS", &[])]),
            (3, vec![(b"tRNS", &[1]), palette]),
            (0, vec![(b"tRNS", &[1])]),
            (0, vec![(b"tRNS", &[0, 0, 0])]),
        ] {
            let file = image(&header(1, 1, 8, color, 0), &more, &[0, 0]);
            assert!(!crate::read_info(&file).unwrap().has_alpha);
            assert_eq!(
                crate::decode_samples(&file).unwrap().channels,
                1 + color / 3 * 2
            );
            assert_eq!(rgba(&file)[3], 255);
        }
        let mut file = image(&header(1, 1, 8, 0, 0), &[(b"tRNS", &[0, 0])], &[0, 0]);
        assert_eq!(rgba(&file)[3], 0);
        file[43] ^= 1;
        assert_eq!(rgba(&file)[3], 255);
    }

    #[test]
    fn interlaced_images() {
        for (width, height) in [
            (1, 1),
            (2, 1),
            (1, 3),
            (4, 4),
            (5, 5),
            (8, 8),
            (9, 17),
            (33, 2),
        ] {
            for depth in [2, 8] {
                let pixel = |x: u32, y: u32| (y * 5 + x * 3 + x * y) as u8 & (255 >> (8 - depth));
                let mut filtered = Vec::new();
                for [left, top, across, down] in PASSES {
                    for y in (top..height).step_by(down as usize) {
                        let row: Vec<u8> = (left..width)
                            .step_by(across as usize)
                            .map(|x| pixel(x, y))
                            .collect();
                        if !row.is_empty() {
                            filtered.push(0);
                            filtered.extend(row.chunks(8 / usize::from(depth)).map(|pixels| {
                                let shifts = (0..8).step_by(usize::from(depth)).rev();
                                pixels.iter().zip(shifts).map(|(p, s)| p << s).sum::<u8>()
                            }));
                        }
                    }
                }
                let file = image(&header(width, height, depth, 0, 1), &[], &filtered);
                let scale = if depth == 2 { 85 } else { 1 };
                let expected: Vec<u8> = (0..width * height)
                    .map(|index| pixel(index % width, index / width) * scale)
                    .collect();
                let samples = crate::decode_samples(&file).unwrap();
                assert_eq!(samples.data, SampleData::U8(expected), "{width}x{height}");
            }
        }
    }

    #[test]
    fn damaged_files() {
        let header = header(4, 3, 8, 2, 0);
        let filtered: Vec<u8> = (0..3 * 13)
            .map(|i| if i % 13 == 0 { 1 } else { i })
            .collect();
        let good = image(&header, &[], &filtered);
        let pixels = rgba(&good);
        // Only the end chunk may be missing.
        for length in 0..good.len() {
            let result = crate::decode_rgba8(&good[..length]);
            match result {
                Ok(image) => assert!(length >= good.len() - 12 && image.data == pixels),
                Err(error) if length < 8 => assert_eq!(error, Error::NotPng),
                Err(error) => assert_eq!(error, Error::UnexpectedEof, "{length}"),
            }
        }
        assert_eq!(rgba(&[&good[..], b"more"].concat()), pixels);
        for (index, name) in [(17, b"IHDR"), (45, b"IDAT")] {
            let mut bad = good.clone();
            bad[index] ^= 1;
            assert_eq!(crate::decode_rgba8(&bad), Err(Error::Checksum(*name)));
        }

        let data = zlib(&filtered);
        let start: (&[u8; 4], &[u8]) = (b"IHDR", &header);
        let end: (&[u8; 4], &[u8]) = (b"IEND", b"");
        let tiny: Vec<(&[u8; 4], &[u8])> = data.chunks(1).map(|byte| (b"IDAT", byte)).collect();
        assert_eq!(rgba(&file(&[&[start], &tiny[..], &[end]].concat())), pixels);
        let longer = zlib(&[&filtered[..], &[0; 99]].concat());
        assert_eq!(rgba(&file(&[start, (b"IDAT", &longer), end])), pixels);
        for chunks in [
            &[start, end][..],
            &[(b"IDAT", &data), end],
            &[start, (b"IDAT", &zlib(&filtered[1..])), end],
            &[start, (b"IDAT", b""), end],
            // Bare Deflate data.
            &[start, (b"IDAT", &data[2..data.len() - 4]), end],
            &[
                start,
                (b"IDAT", &data[..9]),
                (b"tEXt", b""),
                (b"IDAT", &data[9..]),
                end,
            ],
            &[start, (b"ABCD", b""), (b"IDAT", &data), end],
            &[start, start, (b"IDAT", &data), end],
        ] {
            let result = crate::decode_rgba8(&file(chunks));
            assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
        }
        assert_eq!(
            rgba(&file(&[start, (b"abCD", b""), (b"IDAT", &data), end])),
            pixels
        );
    }

    #[test]
    fn sizes_have_limits() {
        let most = (1 << 31) - 1;
        let huge = image(&header(most, most, 16, 6, 1), &[], &[0]);
        assert_eq!(crate::read_info(&huge).unwrap().width, most);
        let mut options = Options::default();
        let decode = |file: &[u8], options| crate::decode_with_options::<u16>(file, &options);
        assert_eq!(decode(&huge, options), Err(Error::Limits));
        options.max_pixels = u64::MAX;
        assert_eq!(decode(&huge, options), Err(Error::Limits));
        options.max_alloc = u64::MAX;
        assert!(decode(&huge, options).is_err());
        // A small file does not get memory for an image that it cannot have.
        let large = image(&header(1 << 20, 1 << 19, 1, 0, 0), &[], &[0]);
        assert_eq!(decode(&large, options), Err(Error::Corrupt("image data")));
        for (width, height) in [(0, 1), (1, 0), (1 << 31, 1), (1, u32::MAX)] {
            let file = image(&header(width, height, 8, 0, 0), &[], &[0, 0]);
            assert_eq!(crate::read_info(&file), Err(Error::Corrupt("size")));
        }
        for (depth, color) in [
            (3, 0),
            (1, 2),
            (16, 3),
            (4, 4),
            (2, 6),
            (8, 1),
            (8, 7),
            (0, 0),
        ] {
            let file = image(&header(1, 1, depth, color, 0), &[], &[0, 0]);
            assert_eq!(crate::read_info(&file), Err(Error::Corrupt("colour type")));
        }
        let small = image(&header(2, 2, 8, 0, 0), &[], &[0; 6]);
        // The image and a row more, the filtered data and two rows.
        for (max_alloc, enough) in [(48 + 6 + 4, true), (48 + 6 + 3, false)] {
            options.max_alloc = max_alloc;
            assert_eq!(decode(&small, options).is_ok(), enough);
        }
        options = Options {
            max_pixels: 3,
            ..Options::default()
        };
        assert_eq!(decode(&small, options), Err(Error::Limits));
    }
}
