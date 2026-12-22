//! TIFF encoding: images in strips or tiles, several pages, in memory or to a writer.

use std::io::{Seek, SeekFrom, Write};
use std::ops::Range;

use heifer_core::{Image, Sample};

use crate::Metadata;
use crate::compression::compress;
use crate::error::Error;
use crate::fax;
use crate::ifd::Endian;
use crate::jpeg_encode;
use crate::metadata;
use crate::parallel;
use crate::samples::{SampleData, Samples};
use crate::tags::Compression;
use crate::writer::{HEADER_SIZE, PageData, write_ifds};

/// Gives `$use` the samples, whatever their type, and the SampleFormat tag for it.
macro_rules! with_samples {
    ($data:expr, |$samples:ident, $format:ident| $use:expr) => {
        with_samples!(@ $data, $samples, $format, $use,
            U8 1, U16 1, U32 1, U64 1, I8 2, I16 2, I32 2, I64 2, F32 3, F64 3)
    };
    (@ $data:expr, $samples:ident, $format:ident, $use:expr, $($kind:ident $value:literal),+) => {
        match $data {
            $(SampleData::$kind($samples) => {
                let $format: u16 = $value;
                $use
            })+
        }
    };
}

const MISSING_ROWS: &str = "rows of a page are missing";

/// Byte order of the encoded TIFF file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ByteOrder {
    /// Little-endian (`II`): the default, native on most machines.
    #[default]
    Little,
    /// Big-endian (`MM`).
    Big,
}

/// Options for encoding TIFF files.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodeOptions {
    /// Compression of every strip or tile: none, PackBits, LZW (the default) or Deflate, which
    /// lose nothing; JPEG, for 8-bit gray or RGB without alpha; or one of the three fax codings,
    /// for gray samples that are all 0 or 255, in [`encode_samples`] and [`Encoder`]. The other
    /// ones are rejected.
    pub compression: Compression,
    /// Byte order of the file. The default is little-endian.
    pub byte_order: ByteOrder,
    /// Predict each sample from the one before it in LZW and Deflate data (predictor 2, or 3 for
    /// floating-point samples). Default: true.
    pub predictor: bool,
    /// Quality of JPEG data on the scale of libjpeg, 1 to 100. Default: 75.
    pub jpeg_quality: u8,
    /// Rows per strip; `0` (the default) picks strips of about 256 KiB. JPEG strips have a
    /// multiple of 16 rows, so this is rounded up for them.
    pub rows_per_strip: u32,
    /// Width and height of the tiles to write instead of strips, multiples of 16. Default: none.
    pub tile_size: Option<(u32, u32)>,
    /// Write a BigTIFF file even if it is small. Files that need more than 4 GiB always are.
    pub big_tiff: bool,
    /// Metadata written in every page. Default: none.
    pub metadata: Metadata,
    /// Threads to use at most; `0` (the default) uses every core. The file does not depend on it.
    pub max_threads: usize,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            compression: Compression::Lzw,
            byte_order: ByteOrder::Little,
            predictor: true,
            jpeg_quality: 75,
            rows_per_strip: 0,
            tile_size: None,
            big_tiff: false,
            metadata: Metadata::default(),
            max_threads: 0,
        }
    }
}

/// Encodes one RGB or RGBA image (`u8` or `u16` samples, 8- or 16-bit depth) as TIFF.
///
/// The alpha channel is written when [`Image::has_alpha`] is set, as an unassociated extra
/// sample. 16-bit samples in a `u8` image are rejected.
pub fn encode<S: Sample>(image: &Image<S>, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    encode_pages(std::slice::from_ref(image), options)
}

/// Encodes several RGB or RGBA images as pages of one TIFF file.
pub fn encode_pages<S: Sample>(
    images: &[Image<S>],
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    if images.is_empty() {
        return Err(Error::InvalidImage("no images to encode"));
    }
    let endian = endian(options);
    let sources = images
        .iter()
        .map(|image| image_source(image, endian))
        .collect::<Result<Vec<_>, _>>()?;
    encode_sources(&sources, options)
}

/// Encodes samples of any type, with any number of channels, as TIFF. Alpha is written as an
/// unassociated extra sample.
pub fn encode_samples(image: &Samples, options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    encode_sources(&[samples_source(image, endian(options))?], options)
}

/// Writes a TIFF file piece by piece, so that an image may be larger than the memory.
///
/// ```
/// use heifer_tiff::{EncodeOptions, Encoder, Metadata, SampleData, Samples};
///
/// let mut file = std::io::Cursor::new(Vec::new());
/// let mut encoder = Encoder::new(&mut file, &EncodeOptions::default());
/// encoder.start_page(1000, &Metadata::default())?;
/// for _ in 0..10 {
///     let gray = SampleData::U8(vec![128; 640 * 100]);
///     encoder.write_rows(&Samples::new(640, 100, 1, gray))?;
/// }
/// encoder.finish()?;
/// # Ok::<(), heifer_tiff::Error>(())
/// ```
pub struct Encoder<W> {
    writer: W,
    options: EncodeOptions,
    /// Bytes written so far.
    position: u64,
    pages: Vec<PageData>,
    /// The page whose rows are not all there yet.
    current: Option<Current>,
    /// Whether a page is not complete, or could not be written: the file cannot be finished.
    failed: bool,
}

/// A page that is being written.
struct Current {
    height: u32,
    metadata: Metadata,
    /// How it is stored, once the first rows tell what they are.
    page: Option<Page>,
    rows_done: usize,
    /// Rows, as the file stores them, that do not fill a strip or a row of tiles yet.
    pending: Vec<u8>,
}

impl<W: Write + Seek> Encoder<W> {
    /// Starts a file at the start of `writer`. The pages have their own metadata: those of
    /// `options` are not used.
    pub fn new(writer: W, options: &EncodeOptions) -> Self {
        Self {
            writer,
            options: options.clone(),
            position: 0,
            pages: Vec::new(),
            current: None,
            failed: false,
        }
    }

    /// Starts a page of `height` rows, after the last row of the page before it.
    pub fn start_page(&mut self, height: u32, metadata: &Metadata) -> Result<(), Error> {
        self.end_page()?;
        self.current = Some(Current {
            height,
            metadata: metadata.clone(),
            page: None,
            rows_done: 0,
            pending: Vec::new(),
        });
        Ok(())
    }

    /// Writes the next rows of the page: `rows.height` of them, any number. The first ones give
    /// the width, the channels and the sample type of the page.
    ///
    /// The cores share the strips or tiles of one call: rows for several of them at once are
    /// faster, and take more memory.
    pub fn write_rows(&mut self, rows: &Samples) -> Result<(), Error> {
        let current = self.current.as_mut();
        let current = current.ok_or(Error::InvalidImage("no page to write rows to"))?;
        let endian = endian(&self.options);
        let source = samples_source(rows, endian)?;
        let page = match &mut current.page {
            Some(page) => page,
            None => {
                let page = Page::new(&source, current.height, &self.options, &current.metadata)?;
                current.page.insert(page)
            }
        };
        if !page.accepts(&source) {
            return Err(Error::InvalidImage("rows differ from the first ones"));
        }
        let row_bytes = page.row_bytes;
        let waiting = current.pending.len() / row_bytes;
        let available = waiting + rows.height as usize;
        let left = current.height as usize - current.rows_done;
        if available > left {
            return Err(Error::InvalidImage("more rows than the page has"));
        }
        if std::mem::replace(&mut self.failed, true) {
            return Err(Error::InvalidImage(MISSING_ROWS));
        }
        let pending = std::mem::take(&mut current.pending);
        let pixel_bytes = row_bytes / source.width as usize;
        let source = Source {
            bytes: source.bytes.filter(|_| waiting == 0),
            fill: Box::new(|y, columns, out| match y.checked_sub(waiting) {
                Some(y) => (source.fill)(y, columns, out),
                None => {
                    let start = y * row_bytes + columns.start * pixel_bytes;
                    out.copy_from_slice(&pending[start..start + out.len()]);
                }
            }),
            ..source
        };
        let ready = if available == left {
            available
        } else {
            available - available % page.data.chunk_height as usize
        };
        if self.position == 0 {
            // Room for the header, which is written last: a file without it is not a valid one.
            self.writer.seek(SeekFrom::Start(0))?;
            self.writer.write_all(&[0; HEADER_SIZE])?;
            self.position = HEADER_SIZE as u64;
        }
        for chunk in page.compress(&source, ready, &self.options)? {
            // Uncompressed strips have nothing between them, like those of `Page::store`.
            if self.position % 2 != 0 && page.compression != Compression::None {
                self.writer.write_all(&[0])?;
                self.position += 1;
            }
            self.writer.write_all(&chunk)?;
            page.data.offsets.push(self.position);
            page.data.byte_counts.push(chunk.len() as u64);
            self.position += chunk.len() as u64;
        }
        current.rows_done += ready;
        current.pending = vec![0; (available - ready) * row_bytes];
        for (y, row) in (ready..).zip(current.pending.chunks_exact_mut(row_bytes)) {
            (source.fill)(y, 0..source.width as usize, row);
        }
        self.failed = false;
        Ok(())
    }

    /// Writes the end of the file and gives the writer back.
    pub fn finish(mut self) -> Result<W, Error> {
        self.end_page()?;
        if self.pages.is_empty() {
            return Err(Error::InvalidImage("no images to encode"));
        }
        let (endian, big) = (endian(&self.options), self.options.big_tiff);
        let mut directories = Vec::new();
        let header = write_ifds(&mut directories, self.position, endian, big, &self.pages)?;
        self.writer.write_all(&directories)?;
        self.writer.seek(SeekFrom::Start(0))?;
        self.writer.write_all(&header)?;
        self.writer.seek(SeekFrom::End(0))?;
        self.writer.flush()?;
        Ok(self.writer)
    }

    fn end_page(&mut self) -> Result<(), Error> {
        if self.failed {
            return Err(Error::InvalidImage(MISSING_ROWS));
        }
        let Some(current) = self.current.take() else {
            return Ok(());
        };
        self.failed = true;
        let page = current
            .page
            .filter(|_| current.rows_done == current.height as usize);
        let page = page.ok_or(Error::InvalidImage(MISSING_ROWS))?;
        self.pages.push(page.data);
        self.failed = false;
        Ok(())
    }
}

fn endian(options: &EncodeOptions) -> Endian {
    match options.byte_order {
        ByteOrder::Little => Endian::Little,
        ByteOrder::Big => Endian::Big,
    }
}

fn store<T: Copy, const N: usize>(samples: &[T], out: &mut [u8], bytes: impl Fn(T) -> [u8; N]) {
    for (out, &sample) in out.as_chunks_mut::<N>().0.iter_mut().zip(samples) {
        *out = bytes(sample);
    }
}

fn check_size(width: u32, height: u32, channels: usize, length: usize) -> Result<(), Error> {
    if width == 0 || height == 0 {
        return Err(Error::InvalidImage("width and height must be non-zero"));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(channels));
    if expected != Some(length) {
        return Err(Error::InvalidImage(
            "data length does not match width and height",
        ));
    }
    Ok(())
}

/// Rows to write.
struct Source<'a> {
    width: u32,
    height: u32,
    channels: usize,
    bits: usize,
    /// The SampleFormat tag.
    format: u16,
    colours: usize,
    /// The channel that is alpha.
    alpha: Option<usize>,
    /// The rows as the file stores them, if they already are.
    bytes: Option<&'a [u8]>,
    /// Writes some columns of a row as the file stores them.
    #[expect(clippy::type_complexity, reason = "used once")]
    fill: Box<dyn Fn(usize, Range<usize>, &mut [u8]) + Sync + 'a>,
}

fn samples_source(image: &Samples, endian: Endian) -> Result<Source<'_>, Error> {
    let channels = usize::from(image.channels);
    if !matches!(image.colours, 1 | 3)
        || image.channels < image.colours
        || image
            .alpha
            .is_some_and(|alpha| !(image.colours..image.channels).contains(&alpha))
    {
        return Err(Error::InvalidImage("channels do not match the colours"));
    }
    let width = image.width as usize;
    let (length, bits, format) = with_samples!(&image.data, |data, format| {
        (
            data.len(),
            8 * size_of_val(&data[..data.len().min(1)]),
            format,
        )
    });
    check_size(image.width, image.height, channels, length)?;
    Ok(Source {
        width: image.width,
        height: image.height,
        channels,
        bits,
        format,
        colours: image.colours.into(),
        alpha: image.alpha.map(usize::from),
        bytes: match &image.data {
            SampleData::U8(data) => Some(data),
            _ => None,
        },
        fill: Box::new(move |y, columns, out| {
            with_samples!(&image.data, |data, _format| {
                let row = (y * width + columns.start) * channels..;
                store(&data[row], out, |value| match endian {
                    Endian::Little => value.to_le_bytes(),
                    Endian::Big => value.to_be_bytes(),
                });
            });
        }),
    })
}

fn image_source<S: Sample>(image: &Image<S>, endian: Endian) -> Result<Source<'_>, Error> {
    let bits = image.bit_depth;
    if !matches!(bits, 8 | 16) || S::depth(bits) != bits {
        return Err(Error::UnsupportedBitsPerSample(u16::from(bits)));
    }
    check_size(image.width, image.height, 4, image.data.len())?;
    // The maximum, not `any`: a loop without an early exit is vectorized.
    let samples = image.data.iter().map(|sample| sample.to_u16());
    if bits == 8 && samples.fold(0, u16::max) > 255 {
        return Err(Error::InvalidImage("8-bit sample is above 255"));
    }
    let row = image.width as usize * 4;
    let pixels = move |y: usize, columns: Range<usize>| {
        let row = &image.data[y * row..][..row];
        &row.as_chunks::<4>().0[columns]
    };
    let has_alpha = image.has_alpha;
    let pair = move |sample: S| match endian {
        Endian::Little => sample.to_u16().to_le_bytes(),
        Endian::Big => sample.to_u16().to_be_bytes(),
    };
    Ok(Source {
        width: image.width,
        height: image.height,
        channels: if has_alpha { 4 } else { 3 },
        bits: bits.into(),
        format: 1,
        colours: 3,
        alpha: has_alpha.then_some(3),
        bytes: None,
        fill: Box::new(move |y, columns, out| {
            let pixels = pixels(y, columns);
            match (bits, has_alpha) {
                (8, false) => {
                    for (out, pixel) in out.as_chunks_mut::<3>().0.iter_mut().zip(pixels) {
                        // One by one: `map` on the array keeps the compiler from vectorizing this.
                        let [r, g, b, _] = *pixel;
                        *out = [r.to_u16() as u8, g.to_u16() as u8, b.to_u16() as u8];
                    }
                }
                (8, true) => store(pixels.as_flattened(), out, |sample| [sample.to_u16() as u8]),
                (_, false) => {
                    for (out, pixel) in out.as_chunks_mut::<6>().0.iter_mut().zip(pixels) {
                        let [r, g, b, _] = *pixel;
                        let (r, g, b) = (pair(r), pair(g), pair(b));
                        *out = [r[0], r[1], g[0], g[1], b[0], b[1]];
                    }
                }
                (_, true) => store(pixels.as_flattened(), out, pair),
            }
        }),
    })
}

/// How a page is cut into strips or tiles and coded.
struct Page {
    data: PageData,
    endian: Endian,
    /// Bytes of a row, before compression.
    row_bytes: usize,
    compression: Compression,
    jpeg: Option<jpeg_encode::Encoder>,
}

/// Buffers of a thread.
#[derive(Default)]
struct Scratch {
    /// A strip or tile before its compression.
    raw: Vec<u8>,
    /// A row, and its bytes grouped by weight.
    line: Vec<u8>,
    grouped: Vec<u8>,
    jpeg: jpeg_encode::Scratch,
}

impl Page {
    /// `height` is the one of the page: `source` may have fewer rows.
    fn new(
        source: &Source<'_>,
        height: u32,
        options: &EncodeOptions,
        metadata: &Metadata,
    ) -> Result<Self, Error> {
        let endian = endian(options);
        let compression = options.compression;
        let row_bytes = (source.width as usize)
            .checked_mul(source.channels * source.bits / 8)
            .ok_or(Error::Limits)?;
        let bytes = source.bits == 8 && source.format == 1;
        let fax = matches!(
            compression,
            Compression::CcittRle | Compression::Group3 | Compression::Group4
        );
        if fax && !(bytes && source.channels == 1) {
            return Err(Error::InvalidImage("fax needs 8-bit gray samples"));
        }
        let is_jpeg = compression == Compression::Jpeg;
        if is_jpeg && !(bytes && source.channels == source.colours) {
            return Err(Error::InvalidImage(
                "JPEG needs 8-bit gray or RGB samples without alpha",
            ));
        }
        let (chunk_width, chunk_height) = match options.tile_size {
            Some((width, height)) => {
                if width == 0 || height == 0 || width % 16 != 0 || height % 16 != 0 {
                    return Err(Error::InvalidImage("tile sizes are multiples of 16"));
                }
                (width, height)
            }
            None => {
                let rows = match options.rows_per_strip {
                    0 => (262_144 / row_bytes).clamp(1, height as usize) as u32,
                    rows => rows,
                };
                let rows = if is_jpeg {
                    rows.next_multiple_of(16)
                } else {
                    rows
                };
                (source.width, rows.min(height))
            }
        };
        if is_jpeg && chunk_width.max(chunk_height) > 65500 {
            return Err(Error::InvalidImage("JPEG needs smaller strips or tiles"));
        }
        let predictor =
            match compression {
                Compression::Lzw | Compression::Deflate if options.predictor => {
                    if source.format == 3 { 3 } else { 2 }
                }
                _ => 1,
            };
        let jpeg =
            is_jpeg.then(|| jpeg_encode::Encoder::new(source.channels, options.jpeg_quality));
        let photometric = match source.colours {
            // 0 is white: fax codes are made for it.
            _ if fax => 0,
            1 => 1,
            _ if is_jpeg => 6,
            _ => 2,
        };
        Ok(Self {
            data: PageData {
                width: source.width,
                height,
                bits: if fax { 1 } else { source.bits as u16 },
                format: source.format,
                channels: source.channels as u16,
                colours: source.colours as u16,
                alpha: source.alpha,
                photometric,
                compression: compression.code(),
                predictor,
                tiled: options.tile_size.is_some(),
                chunk_width,
                chunk_height,
                jpeg_tables: jpeg.as_ref().map(jpeg_encode::Encoder::tables),
                offsets: Vec::new(),
                byte_counts: Vec::new(),
                metadata: metadata::to_tags(metadata, endian)?,
            },
            endian,
            row_bytes,
            compression,
            jpeg,
        })
    }

    /// Whether `source` has rows of this page.
    fn accepts(&self, source: &Source<'_>) -> bool {
        let page = &self.data;
        page.width == source.width
            && usize::from(page.channels) == source.channels
            && usize::from(page.colours) == source.colours
            && page.alpha == source.alpha
            && page.format == source.format
            && self.row_bytes == source.width as usize * source.channels * source.bits / 8
    }

    /// Compresses the strips or tiles of the `rows` first rows of `source`.
    fn compress(
        &self,
        source: &Source<'_>,
        rows: usize,
        options: &EncodeOptions,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let (width, height) = (
            self.data.chunk_width as usize,
            self.data.chunk_height as usize,
        );
        let page_width = self.data.width as usize;
        let across = page_width.div_ceil(width);
        let mut chunks = vec![Vec::new(); across * rows.div_ceil(height)];
        let threads = parallel::threads(options.max_threads, chunks.len(), page_width * rows);
        parallel::for_each(
            threads,
            chunks.iter_mut().enumerate(),
            Scratch::default,
            |scratch, (index, target)| {
                let (x, y) = (index % across * width, index / across * height);
                self.compress_chunk(source, x, y..rows.min(y + height), scratch, target)
            },
        )?;
        Ok(chunks)
    }

    /// Compresses the strip or tile that starts at column `x`.
    fn compress_chunk(
        &self,
        source: &Source<'_>,
        x: usize,
        rows: Range<usize>,
        scratch: &mut Scratch,
        target: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let pixel_bytes = source.channels * source.bits / 8;
        let width = self.data.chunk_width as usize;
        let row_bytes = width * pixel_bytes;
        let predictor = self.data.predictor;
        if let (Some(bytes), 1, false) = (source.bytes, predictor, self.data.tiled) {
            let bytes = &bytes[rows.start * row_bytes..rows.end * row_bytes];
            return self.code(bytes, &mut scratch.jpeg, target);
        }

        let columns = x..(x + width).min(source.width as usize);
        let used = columns.len() * pixel_bytes;
        let height = if self.data.tiled {
            self.data.chunk_height as usize
        } else {
            rows.len()
        };
        scratch.raw.resize(height * row_bytes, 0);
        scratch.line.resize(row_bytes, 0);
        scratch.grouped.resize(row_bytes, 0);
        for (y, out) in rows.clone().zip(scratch.raw.chunks_exact_mut(row_bytes)) {
            let fill = |line: &mut [u8]| {
                (source.fill)(y, columns.clone(), &mut line[..used]);
                // Outside the image, tiles repeat the last pixel, which costs the least.
                for at in used..row_bytes {
                    line[at] = line[at - pixel_bytes];
                }
            };
            if predictor == 1 {
                fill(out);
                continue;
            }
            let line = &mut scratch.line;
            fill(line);
            if predictor == 3 {
                let size = source.bits / 8;
                group_bytes(line, size, self.endian, &mut scratch.grouped);
                predict(&scratch.grouped, out, source.channels, 8, self.endian);
            } else {
                predict(line, out, source.channels, source.bits, self.endian);
            }
        }
        for y in rows.len()..height {
            let last = (y - 1) * row_bytes..y * row_bytes;
            scratch.raw.copy_within(last, y * row_bytes);
        }
        self.code(&scratch.raw, &mut scratch.jpeg, target)
    }

    fn code(
        &self,
        raw: &[u8],
        scratch: &mut jpeg_encode::Scratch,
        target: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let width = self.data.chunk_width as usize;
        let coding = match self.compression {
            Compression::CcittRle => fax::Coding::Rows,
            Compression::Group3 => fax::Coding::Group3 {
                two_dimensional: false,
            },
            Compression::Group4 => fax::Coding::Group4,
            compression => {
                if let Some(jpeg) = &self.jpeg {
                    jpeg.encode(raw, width, scratch, target);
                    return Ok(());
                }
                let row_bytes = width * self.row_bytes / self.data.width as usize;
                return compress(compression, raw, row_bytes, target);
            }
        };
        fax::encode(raw, coding, width, target)
    }
}

fn encode_sources(sources: &[Source<'_>], options: &EncodeOptions) -> Result<Vec<u8>, Error> {
    let mut out = vec![0; HEADER_SIZE];
    let mut pages = Vec::with_capacity(sources.len());
    for source in sources {
        let mut page = Page::new(source, source.height, options, &options.metadata)?;
        if page.compression == Compression::None && !page.data.tiled {
            page.store(source, options, &mut out)?;
        } else {
            let chunks = page.compress(source, source.height as usize, options)?;
            out.reserve(chunks.iter().map(|chunk| chunk.len() + 1).sum::<usize>() + 1024);
            for chunk in &chunks {
                if out.len() % 2 != 0 {
                    out.push(0);
                }
                page.data.offsets.push(out.len() as u64);
                page.data.byte_counts.push(chunk.len() as u64);
                out.extend_from_slice(chunk);
            }
        }
        pages.push(page.data);
    }
    let header = write_ifds(&mut out, 0, endian(options), options.big_tiff, &pages)?;
    out[..header.len()].copy_from_slice(&header);
    Ok(out)
}

impl Page {
    /// Appends the strips of an image to `out`, uncompressed.
    fn store(
        &mut self,
        source: &Source<'_>,
        options: &EncodeOptions,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let (row_bytes, height) = (self.row_bytes, source.height as usize);
        let total = row_bytes.checked_mul(height).ok_or(Error::Limits)?;
        let strip_bytes = self.data.chunk_height as usize * row_bytes;
        let start = out.len();
        for done in (0..total).step_by(strip_bytes) {
            self.data.offsets.push((start + done) as u64);
            let count = strip_bytes.min(total - done);
            self.data.byte_counts.push(count as u64);
        }
        if let Some(bytes) = source.bytes {
            // One copy: threads would only wait for the memory.
            out.reserve_exact(total + 1024);
            out.extend_from_slice(bytes);
            return Ok(());
        }
        let columns = 0..source.width as usize;
        let pixels = columns.len() * height;
        let threads = parallel::threads(options.max_threads, self.data.offsets.len(), pixels);
        if threads == 1 {
            out.reserve_exact(total + 1024);
            let mut line = vec![0; row_bytes];
            for row in 0..height {
                (source.fill)(row, columns.clone(), &mut line);
                out.extend_from_slice(&line);
            }
            return Ok(());
        }
        // Fresh zeroed memory costs nothing until the threads fill it, unlike `resize`.
        let mut grown = vec![0; start + total + 1024];
        grown[..start].copy_from_slice(out);
        grown.truncate(start + total);
        *out = grown;
        let strips = out[start..].chunks_mut(strip_bytes).enumerate();
        parallel::for_each(
            threads,
            strips,
            || (),
            |(), (strip, target)| {
                let first = strip * self.data.chunk_height as usize;
                for (row, target) in (first..).zip(target.chunks_exact_mut(row_bytes)) {
                    (source.fill)(row, columns.clone(), target);
                }
                Ok(())
            },
        )
    }
}

/// Replaces each sample of a row by its difference with the one before it in its channel.
fn predict(row: &[u8], out: &mut [u8], channels: usize, bits: usize, endian: Endian) {
    macro_rules! differences {
        ($($depth:pat => $type:ty),+) => {
            match (bits, endian) {
                $(
                    ($depth, Endian::Little) => {
                        differences(row, out, channels, |value, before| {
                            <$type>::from_le_bytes(value)
                                .wrapping_sub(<$type>::from_le_bytes(before))
                                .to_le_bytes()
                        });
                    }
                    ($depth, Endian::Big) => {
                        differences(row, out, channels, |value, before| {
                            <$type>::from_be_bytes(value)
                                .wrapping_sub(<$type>::from_be_bytes(before))
                                .to_be_bytes()
                        });
                    }
                )+
            }
        };
    }
    differences!(8 => u8, 16 => u16, 32 => u32, _ => u64);
}

#[inline(always)]
fn differences<const SIZE: usize>(
    row: &[u8],
    out: &mut [u8],
    channels: usize,
    subtract: impl Fn([u8; SIZE], [u8; SIZE]) -> [u8; SIZE],
) {
    let (row, out) = (row.as_chunks().0, out.as_chunks_mut().0);
    out[..channels].copy_from_slice(&row[..channels]);
    let pairs = row[channels..].iter().zip(row);
    for (out, (&value, &before)) in out[channels..].iter_mut().zip(pairs) {
        *out = subtract(value, before);
    }
}

/// Groups the bytes of the samples of a row by weight, highest first, for predictor 3.
fn group_bytes(row: &[u8], size: usize, endian: Endian, out: &mut [u8]) {
    let count = row.len() / size;
    for (weight, bytes) in out.chunks_exact_mut(count).enumerate() {
        let position = match endian {
            Endian::Big => weight,
            Endian::Little => size - 1 - weight,
        };
        for (byte, sample) in bytes.iter_mut().zip(row.chunks_exact(size)) {
            *byte = sample[position];
        }
    }
}
