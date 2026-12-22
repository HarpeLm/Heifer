//! RIFF container of WebP files (RFC 9649 §2).

use crate::{Error, vp8l};

/// Flags of the `VP8X` chunk.
const HAS_ICC: u8 = 0x20;
const HAS_ALPHA: u8 = 0x10;
const HAS_EXIF: u8 = 0x08;
const HAS_XMP: u8 = 0x04;
const HAS_ANIMATION: u8 = 0x02;

/// A parsed WebP file. It borrows the compressed data and metadata from the input.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WebpFile<'a> {
    /// Width of the canvas, in pixels.
    pub width: u32,
    /// Height of the canvas, in pixels.
    pub height: u32,
    /// Whether the image may have transparent pixels.
    pub has_alpha: bool,
    /// ICC colour profile.
    pub icc: Option<&'a [u8]>,
    /// Exif metadata.
    pub exif: Option<&'a [u8]>,
    /// XMP metadata.
    pub xmp: Option<&'a [u8]>,
    /// Parameters of an animation; `None` for a still image.
    pub animation: Option<Animation>,
    /// The frames in display order. A still image has exactly one, that covers the canvas.
    pub frames: Vec<Frame<'a>>,
}

/// Parameters that apply to a whole animation (`ANIM` chunk).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Animation {
    /// Suggested background colour: red, green, blue, alpha.
    pub background: [u8; 4],
    /// Number of times to play the animation; 0 means forever.
    pub loop_count: u16,
}

/// One image of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Frame<'a> {
    /// Distance from the left of the canvas, in pixels.
    pub x: u32,
    /// Distance from the top of the canvas, in pixels.
    pub y: u32,
    /// Width in pixels, the same as in the bitstream.
    pub width: u32,
    /// Height in pixels, the same as in the bitstream.
    pub height: u32,
    /// Time to show the frame, in milliseconds.
    pub duration_ms: u32,
    /// Whether to blend the frame over the canvas instead of replacing its pixels.
    pub blend: bool,
    /// Whether to clear the frame's rectangle to the background after showing it.
    pub dispose: bool,
    /// Payload of the `ALPH` chunk of a lossy frame, with its first byte of flags.
    pub alpha: Option<&'a [u8]>,
    /// The compressed pixels.
    pub bitstream: Bitstream<'a>,
}

/// Payload of an image chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bitstream<'a> {
    /// A `VP8 ` chunk.
    Lossy(&'a [u8]),
    /// A `VP8L` chunk.
    Lossless(&'a [u8]),
}

impl Bitstream<'_> {
    /// Width, height and whether the bitstream itself announces transparency.
    fn header(&self) -> Result<(u32, u32, bool), Error> {
        match self {
            Self::Lossy(data) => vp8_size(data).map(|(width, height)| (width, height, false)),
            Self::Lossless(data) => {
                vp8l::read_header(data).map(|h| (h.width, h.height, h.has_alpha))
            }
        }
    }
}

/// Reads the picture size in the header of a VP8 key frame (RFC 6386 §9.1).
fn vp8_size(data: &[u8]) -> Result<(u32, u32), Error> {
    let header = data.first_chunk::<10>().ok_or(Error::UnexpectedEof)?;
    if header[0] & 1 != 0 {
        return Err(Error::Invalid("VP8 image is not a key frame"));
    }
    if header[3..6] != [0x9D, 0x01, 0x2A] {
        return Err(Error::Invalid("VP8 start code"));
    }
    // The two high bits of each field are an upscaling hint, which decoders of images ignore.
    let side = |i| u32::from(u16::from_le_bytes([header[i], header[i + 1]]) & 0x3FFF);
    let (width, height) = (side(6), side(8));
    if width == 0 || height == 0 {
        return Err(Error::Invalid("empty VP8 image"));
    }
    Ok((width, height))
}

/// A chunk whose payload may end before its declared size.
struct Chunk<'a> {
    id: [u8; 4],
    data: &'a [u8],
    truncated: bool,
}

impl<'a> Chunk<'a> {
    /// The payload, or an error when some of it is missing.
    fn complete(&self) -> Result<&'a [u8], Error> {
        if self.truncated {
            return Err(Error::UnexpectedEof);
        }
        Ok(self.data)
    }
}

/// Iterates over consecutive chunks. Stops where fewer bytes than a chunk header are left.
struct Chunks<'a>(&'a [u8]);

impl<'a> Iterator for Chunks<'a> {
    type Item = Chunk<'a>;

    fn next(&mut self) -> Option<Chunk<'a>> {
        let (header, rest) = self.0.split_first_chunk::<8>()?;
        let [a, b, c, d, size @ ..] = *header;
        let size = usize::try_from(u32::from_le_bytes(size)).unwrap_or(usize::MAX);
        let truncated = size > rest.len();
        let (data, rest) = rest.split_at(size.min(rest.len()));
        // The padding of the last chunk is missing from some files.
        self.0 = rest.get(size & 1..).unwrap_or_default();
        Some(Chunk {
            id: [a, b, c, d],
            data,
            truncated,
        })
    }
}

/// Reads a 24-bit little-endian integer at `at`.
fn u24(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], 0])
}

impl<'a> WebpFile<'a> {
    /// Parses the structure of a file, without decoding pixels.
    ///
    /// Unknown chunks and data after the end of the RIFF chunk are ignored, and so are metadata
    /// cut short. Missing image data is an error.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let header = bytes.first_chunk::<12>().ok_or(Error::UnexpectedEof)?;
        if header[..4] != *b"RIFF" || header[8..] != *b"WEBP" {
            return Err(Error::Invalid("not a WebP file"));
        }
        // The RIFF size counts from the form type. Too large a size does no harm by itself: a chunk
        // that is really cut short is found below.
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        let end = usize::try_from(size)
            .unwrap_or(usize::MAX)
            .saturating_add(8)
            .min(bytes.len());
        let body = bytes
            .get(12..end)
            .ok_or(Error::Invalid("RIFF size smaller than its header"))?;

        match Chunks(body).next() {
            Some(chunk) if chunk.id == *b"VP8X" => Self::parse_extended(chunk.complete()?, body),
            Some(_) => {
                let frame = still_frame(body)?;
                Ok(Self {
                    width: frame.width,
                    height: frame.height,
                    has_alpha: frame.has_alpha()?,
                    icc: None,
                    exif: None,
                    xmp: None,
                    animation: None,
                    frames: vec![frame],
                })
            }
            None => Err(Error::UnexpectedEof),
        }
    }

    /// Parses a file that starts with a `VP8X` chunk of payload `header`.
    fn parse_extended(header: &[u8], body: &'a [u8]) -> Result<Self, Error> {
        if header.len() < 10 {
            return Err(Error::Invalid("VP8X chunk too short"));
        }
        let flags = header[0];
        let (width, height) = (u24(header, 4) + 1, u24(header, 7) + 1);
        if width.checked_mul(height).is_none() {
            return Err(Error::Invalid("canvas too large"));
        }

        // Metadata counts only when its flag is set, as in libwebp. The first of each kind wins.
        let metadata = |flag: u8, id: &[u8; 4]| {
            Chunks(body)
                .find(|chunk| flags & flag != 0 && chunk.id == *id)
                .and_then(|chunk| chunk.complete().ok())
        };
        let (animation, frames) = if flags & HAS_ANIMATION != 0 {
            let (animation, frames) = animated_frames(body, width, height)?;
            (Some(animation), frames)
        } else {
            let frame = still_frame(body)?;
            if (frame.width, frame.height) != (width, height) {
                return Err(Error::Invalid("image and canvas sizes differ"));
            }
            (None, vec![frame])
        };
        let mut has_alpha = flags & HAS_ALPHA != 0;
        for frame in &frames {
            has_alpha |= frame.has_alpha()?;
        }
        // The canvas of an animation starts transparent, and so is what a frame leaves once
        // disposed.
        has_alpha |= (frames[0].width, frames[0].height) != (width, height)
            || frames[..frames.len() - 1].iter().any(|frame| frame.dispose);
        Ok(Self {
            width,
            height,
            has_alpha,
            icc: metadata(HAS_ICC, b"ICCP"),
            exif: metadata(HAS_EXIF, b"EXIF"),
            xmp: metadata(HAS_XMP, b"XMP "),
            animation,
            frames,
        })
    }
}

impl<'a> Frame<'a> {
    /// Finds the image among `chunks`, and the alpha plane before it. The other fields describe a
    /// still image.
    fn find(chunks: Chunks<'a>) -> Result<Self, Error> {
        let mut alpha = None;
        for chunk in chunks {
            let bitstream = match &chunk.id {
                b"ALPH" => {
                    let data = chunk.complete()?;
                    alpha = alpha.or(Some(data));
                    continue;
                }
                b"VP8 " => Bitstream::Lossy(chunk.complete()?),
                b"VP8L" => {
                    // This format has its own alpha channel.
                    alpha = None;
                    Bitstream::Lossless(chunk.complete()?)
                }
                _ if chunk.truncated => return Err(Error::UnexpectedEof),
                _ => continue,
            };
            let (width, height, _) = bitstream.header()?;
            return Ok(Self {
                x: 0,
                y: 0,
                width,
                height,
                duration_ms: 0,
                blend: false,
                dispose: false,
                alpha,
                bitstream,
            });
        }
        Err(Error::Invalid("no image data"))
    }

    /// Whether the frame's own data announce transparency.
    pub(crate) fn has_alpha(&self) -> Result<bool, Error> {
        Ok(self.alpha.is_some() || self.bitstream.header()?.2)
    }
}

fn still_frame(body: &[u8]) -> Result<Frame<'_>, Error> {
    Frame::find(Chunks(body))
}

/// Reads the `ANIM` chunk and the `ANMF` chunks after it.
fn animated_frames(
    body: &[u8],
    canvas_width: u32,
    canvas_height: u32,
) -> Result<(Animation, Vec<Frame<'_>>), Error> {
    let mut animation = None;
    let mut frames = Vec::new();
    for chunk in Chunks(body) {
        match &chunk.id {
            b"ANIM" if animation.is_none() => {
                let [b, g, r, a, loops @ ..] = *chunk
                    .complete()?
                    .first_chunk::<6>()
                    .ok_or(Error::Invalid("ANIM chunk too short"))?;
                animation = Some(Animation {
                    background: [r, g, b, a],
                    loop_count: u16::from_le_bytes(loops),
                });
            }
            b"ANMF" => {
                if animation.is_none() {
                    return Err(Error::Invalid("animation frame before the ANIM chunk"));
                }
                let (header, data) = chunk
                    .complete()?
                    .split_first_chunk::<16>()
                    .ok_or(Error::Invalid("ANMF chunk too short"))?;
                let frame = Frame {
                    x: 2 * u24(header, 0),
                    y: 2 * u24(header, 3),
                    duration_ms: u24(header, 12),
                    blend: header[15] & 2 == 0,
                    dispose: header[15] & 1 != 0,
                    ..Frame::find(Chunks(data))?
                };
                if (frame.width, frame.height) != (u24(header, 6) + 1, u24(header, 9) + 1) {
                    return Err(Error::Invalid("image and frame sizes differ"));
                }
                // No overflow: offsets have 25 bits, sizes 14.
                if frame.x + frame.width > canvas_width || frame.y + frame.height > canvas_height {
                    return Err(Error::Invalid("frame outside the canvas"));
                }
                frames.push(frame);
            }
            _ => {}
        }
    }
    match animation {
        Some(animation) if !frames.is_empty() => Ok((animation, frames)),
        _ => Err(Error::Invalid("animation without frames")),
    }
}
