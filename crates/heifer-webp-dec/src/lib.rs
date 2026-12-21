//! WebP decoder: lossy (VP8, RFC 6386) and lossless (VP8L, RFC 9649) images, alpha and animation.

pub mod alpha;
pub mod animation;
pub mod container;
pub mod vp8;
pub mod vp8l;

use container::{Bitstream, WebpFile};

/// A decoded image.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WebpImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Whether the file announces transparent pixels, or composing its frames leaves some. `rgba`
    /// holds the decoded alpha either way.
    pub has_alpha: bool,
    /// Pixels in rows, 4 bytes each: red, green, blue, alpha, not premultiplied.
    pub rgba: Vec<u8>,
}

/// Decodes a WebP file on all available cores, or the first frame of an animation, on a transparent
/// canvas. Images of more than `max_pixels` pixels are refused before anything is allocated for
/// them.
pub fn decode(bytes: &[u8], max_pixels: u64) -> Result<WebpImage, Error> {
    decode_with_threads(bytes, max_pixels, 0)
}

/// Like [`decode`], on up to `threads` threads; 0 uses all available cores. The image is the same
/// with any number of threads.
pub fn decode_with_threads(
    bytes: &[u8],
    max_pixels: u64,
    threads: usize,
) -> Result<WebpImage, Error> {
    let file = WebpFile::parse(bytes)?;
    check_size(&file, max_pixels)?;
    let first = &file.frames[0];
    let threads = vp8::available(threads);
    let size = (first.width, first.height);
    let pixels = decode_picture(first.bitstream, first.alpha, size, max_pixels, threads)?;
    Ok(WebpImage {
        width: file.width,
        height: file.height,
        has_alpha: file.has_alpha,
        rgba: animation::first_canvas(&file, pixels),
    })
}

/// Checks that the canvas has at most `max_pixels` pixels and fits in memory.
fn check_size(file: &WebpFile, max_pixels: u64) -> Result<(), Error> {
    let pixels = u64::from(file.width) * u64::from(file.height);
    if pixels > max_pixels || pixels > isize::MAX as u64 / 4 {
        return Err(Error::TooLarge);
    }
    Ok(())
}

/// Pixels that make a thread for the alpha plane worth it.
const ALPHA_THREAD_PIXELS: usize = 1 << 16;

/// Decodes one image to RGBA, with the payload of its `ALPH` chunk if it has one, on up to
/// `threads` threads.
fn decode_picture(
    bitstream: Bitstream,
    alpha: Option<&[u8]>,
    (width, height): (u32, u32),
    max_pixels: u64,
    threads: usize,
) -> Result<Vec<u8>, Error> {
    let data = match bitstream {
        Bitstream::Lossy(data) => data,
        Bitstream::Lossless(data) => return Ok(vp8l::decode(data, max_pixels)?.rgba),
    };
    let Some(alpha) = alpha else {
        let image = vp8::decode_with_threads(data, max_pixels, threads)?;
        return Ok(image.to_rgba_with_threads(threads));
    };
    let decode_alpha = || alpha::decode(alpha, width, height);
    let pixels = width as usize * height as usize;
    let (image, alpha) = if threads > 1 && pixels >= ALPHA_THREAD_PIXELS {
        std::thread::scope(|scope| {
            let alpha = scope.spawn(decode_alpha);
            let image = vp8::decode_with_threads(data, max_pixels, threads - 1);
            let alpha = alpha.join();
            (
                image,
                alpha.unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            )
        })
    } else {
        let image = vp8::decode_with_threads(data, max_pixels, threads);
        (image, decode_alpha())
    };
    // The error is the same in both cases when the two streams are bad.
    let (image, alpha) = (image?, alpha?);
    let mut rgba = image.to_rgba_with_threads(threads);
    alpha::store(&alpha, &mut rgba, threads);
    Ok(rgba)
}

/// Errors returned while reading a WebP file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The data ended before a complete syntax element could be read.
    UnexpectedEof,
    /// A syntax element has a value forbidden by the specification.
    Invalid(&'static str),
    /// A valid feature this decoder does not handle.
    Unsupported(&'static str),
    /// The image has more pixels than the caller allows.
    TooLarge,
    /// The decode was cancelled through its `DecodeControl`.
    Cancelled,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnexpectedEof => f.write_str("unexpected end of data"),
            Self::Invalid(msg) => write!(f, "invalid WebP: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported WebP feature: {msg}"),
            Self::TooLarge => f.write_str("the image has too many pixels"),
            Self::Cancelled => f.write_str("decoding cancelled"),
        }
    }
}

impl std::error::Error for Error {}
