//! Reading of whole files.

use std::mem::size_of;

use crate::decode::{COEFFICIENTS, Picture, batch, decode_picture, unsupported};
use crate::frame::Frame;
use crate::output::{Colour, buffers, write_rgba, write_samples};
use crate::parallel::{most_threads, threads};
use crate::read_metadata::{exif, is_jfif, orientation};
use crate::stream::{Reader, Tables};
use crate::{ColorType, Error, Image, ImageInfo, Options, Sample, Samples};

/// What a file says before its first scan.
struct Header<'a> {
    data: &'a [u8],
    info: ImageInfo,
    frame: Frame,
    colour: Colour,
    /// The bytes after the header of the first scan.
    left: usize,
}

impl<'a> Header<'a> {
    fn read(data: &'a [u8]) -> Result<Self, Error> {
        if !data.starts_with(&[0xFF, 0xD8]) {
            return Err(Error::NotJpeg);
        }
        let mut reader = Reader::new(data, true);
        let mut frame: Option<Frame> = None;
        let mut jfif = false;
        // The transform that an Adobe marker gives.
        let mut adobe = None;
        let mut turned = None;
        let mut has_exif = false;
        loop {
            let marker = reader.marker().ok_or(Error::UnexpectedEof)?;
            match marker {
                0xD8 => continue,
                0xD9 => return Err(Error::Corrupt("no image")),
                _ => {}
            }
            if let Some(error) = unsupported(marker) {
                return Err(error);
            }
            let segment = reader.segment()?;
            match marker {
                0xC0..=0xC2 => {
                    if frame.is_some() {
                        return Err(Error::Corrupt("frame"));
                    }
                    frame = Some(Frame::parse(segment, marker == 0xC2, true)?);
                }
                0xDA => break,
                0xE0 => jfif |= is_jfif(segment),
                0xE1 if !has_exif => {
                    if let Some(exif) = exif(segment) {
                        has_exif = true;
                        turned = orientation(exif);
                    }
                }
                0xEE if segment.starts_with(b"Adobe") && segment.len() >= 12 => {
                    adobe = Some(segment[11]);
                }
                _ => {}
            }
        }
        let mut frame = frame.ok_or(Error::Corrupt("no frame"))?;
        let left = reader.left();
        if frame.height == 0 {
            frame.height = number_of_lines(reader)?;
        }
        let (color_type, colour) = colours(&frame, jfif, adobe)?;
        let mut sampling = [(0, 0); 4];
        for (sampling, part) in sampling.iter_mut().zip(&frame.components) {
            *sampling = (part.horizontal as u8, part.vertical as u8);
        }
        let info = ImageInfo {
            width: frame.width as u32,
            height: frame.height as u32,
            color_type,
            sampling,
            progressive: frame.progressive,
            orientation: turned,
        };
        Ok(Self {
            data,
            info,
            frame,
            colour,
            left,
        })
    }

    /// Decodes the image, for an output of `sample` bytes per sample and `channels` channels. Gives
    /// the number of threads to go on with too.
    fn decode(
        &self,
        options: &Options,
        channels: usize,
        sample: usize,
    ) -> Result<(Picture, usize), Error> {
        let (width, height) = (self.frame.width, self.frame.height);
        let pixels = width as u64 * height as u64;
        // The coefficients are gone when the output comes.
        let output = pixels * (channels * sample) as u64;
        let (mut samples, mut coefficients, mut least) = (0, 0, 0);
        for component in &self.frame.components {
            let (across, down) = self.frame.padded(component);
            samples += 64 * (across * down) as u64;
            if self.frame.progressive {
                coefficients += (across * down) as u64 * COEFFICIENTS as u64;
            }
            let (width, height) = self.frame.size(component);
            least += (width.div_ceil(8) * height.div_ceil(8)) as u64;
        }
        // A row of units has this many blocks at most.
        let padded = self.frame.components.iter().map(|part| {
            let (across, _) = self.frame.padded(part);
            across * part.vertical
        });
        let mut buffers = buffers(width, self.frame.components.len());
        let most = most_threads(width * height);
        if most > 1 {
            buffers = most * (buffers + batch(padded.sum()));
        }
        let memory =
            samples + coefficients.max(output) + buffers as u64 + self.data.len() as u64 + TABLES;
        // No allocation can be larger than half of the address space.
        let most = options.max_alloc.min(isize::MAX as u64);
        if pixels > options.max_pixels || memory > most {
            return Err(Error::Limits);
        }
        // Each block takes at least a bit for its average, and a sequential one another for its
        // end. This keeps tiny files from allocating large images.
        let blocks_per_byte = if self.frame.progressive { 8 } else { 4 };
        if least > blocks_per_byte * self.left as u64 {
            return Err(Error::UnexpectedEof);
        }
        let threads = threads(options.max_threads, width * height);
        let accept = |frame: &mut Frame| {
            frame.height = height;
            Ok(())
        };
        let reader = Reader::new(self.data, true);
        let picture = decode_picture(reader, Tables::standard(), threads, accept)?;
        Ok((picture, threads))
    }
}

/// More than the tables of the codes and the lists of what threads do.
const TABLES: u64 = 1 << 18;

/// The height that a `DNL` segment gives after the first scan.
fn number_of_lines(mut reader: Reader<'_>) -> Result<usize, Error> {
    // The next marker that is not between the coefficients.
    if reader.marker().ok_or(Error::UnexpectedEof)? != 0xDC {
        return Err(Error::Corrupt("height"));
    }
    match *reader.segment()? {
        [high, low] if (high, low) != (0, 0) => Ok(u16::from_be_bytes([high, low]).into()),
        _ => Err(Error::Corrupt("height")),
    }
}

/// The colours that the components have, by the rules of libjpeg.
fn colours(frame: &Frame, jfif: bool, adobe: Option<u8>) -> Result<(ColorType, Colour), Error> {
    Ok(match frame.components.as_slice() {
        [_] => (ColorType::Gray, Colour::Same),
        [a, b, c] => {
            let rgb = !jfif
                && match adobe {
                    Some(transform) => transform == 0,
                    None => [a.id, b.id, c.id] == *b"RGB",
                };
            if rgb {
                (ColorType::Rgb, Colour::Same)
            } else {
                (ColorType::YCbCr, Colour::YCbCr)
            }
        }
        [_, _, _, _] => match adobe {
            Some(0) => (ColorType::Cmyk, Colour::InvertedCmyk),
            // 2 says so, and libjpeg takes the codes it does not know for the same.
            Some(_) => (ColorType::Ycck, Colour::Ycck),
            None => (ColorType::Cmyk, Colour::Same),
        },
        _ => return Err(Error::Unsupported("number of components")),
    })
}

pub(crate) fn read_info(data: &[u8]) -> Result<ImageInfo, Error> {
    Ok(Header::read(data)?.info)
}

pub(crate) fn decode_samples(data: &[u8], options: &Options) -> Result<Samples, Error> {
    let header = Header::read(data)?;
    let (width, height) = (header.info.width, header.info.height);
    let channels = header.frame.components.len();
    let (picture, threads) = header.decode(options, channels, 1)?;
    let mut out = vec![0; header.frame.width * header.frame.height * channels];
    write_samples(&picture, header.colour, threads, &mut out)?;
    Ok(Samples::new(width, height, channels as u8, out))
}

pub(crate) fn decode<S: Sample>(data: &[u8], options: &Options) -> Result<Image<S>, Error> {
    let header = Header::read(data)?;
    let (width, height) = (header.info.width, header.info.height);
    let (picture, threads) = header.decode(options, 4, size_of::<S>())?;
    let mut out = vec![S::default(); header.frame.width * header.frame.height * 4];
    write_rgba(&picture, header.colour, threads, &mut out)?;
    Ok(Image::new(width, height, 8, false, out))
}
