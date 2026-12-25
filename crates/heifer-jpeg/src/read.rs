//! Decoding of whole files: gray and YCbCr ones for now.

use crate::decode::{Tables, decode as decode_stream};
use crate::{ColorType, Error, Image, ImageInfo, Options, Sample, Samples};

pub(crate) fn read_info(data: &[u8]) -> Result<ImageInfo, Error> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return Err(Error::NotJpeg);
    }
    let mut at = 2;
    loop {
        let rest = data.get(at..).unwrap_or_default();
        let &[0xFF, marker, high, low] = rest.first_chunk().ok_or(Error::UnexpectedEof)? else {
            return Err(Error::Corrupt("marker"));
        };
        let end = 2 + usize::from(u16::from_be_bytes([high, low]));
        let segment = rest.get(4..end).ok_or(Error::UnexpectedEof)?;
        at += end;
        match marker {
            0xC0..=0xC2 => return frame(segment, marker == 0xC2),
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                return Err(Error::Unsupported("lossless or arithmetic coding"));
            }
            0xDA => return Err(Error::Corrupt("no frame")),
            _ => {}
        }
    }
}

fn frame(segment: &[u8], progressive: bool) -> Result<ImageInfo, Error> {
    let &[precision, h1, h0, w1, w0, count, ref components @ ..] = segment else {
        return Err(Error::Corrupt("frame"));
    };
    if precision != 8 {
        return Err(Error::UnsupportedPrecision(precision));
    }
    let color_type = match count {
        1 => ColorType::Gray,
        3 => ColorType::YCbCr,
        _ => return Err(Error::Unsupported("number of components")),
    };
    let mut sampling = [(0, 0); 4];
    for (sampling, component) in sampling.iter_mut().zip(components.chunks_exact(3)) {
        *sampling = (component[1] >> 4, component[1] & 15);
    }
    let (width, height) = (
        u16::from_be_bytes([w1, w0]).into(),
        u16::from_be_bytes([h1, h0]).into(),
    );
    if width == 0 || height == 0 {
        return Err(Error::Corrupt("size"));
    }
    Ok(ImageInfo {
        width,
        height,
        color_type,
        sampling,
        progressive,
        orientation: None,
    })
}

pub(crate) fn decode_samples(data: &[u8], options: &Options) -> Result<Samples, Error> {
    let info = read_info(data)?;
    let channels = if info.color_type == ColorType::Gray {
        1
    } else {
        3
    };
    let pixels = u64::from(info.width) * u64::from(info.height);
    // The samples, and at most 16 bits for each coefficient of a progressive file, with a margin
    // for the blocks at the edges.
    if pixels > options.max_pixels || (pixels + (1 << 20)) * channels * 4 > options.max_alloc {
        return Err(Error::Limits);
    }
    let mut out = vec![0; (pixels * channels) as usize];
    let (width, channels) = (info.width as usize, channels as usize);
    decode_stream(data, &Tables::default(), width, channels, true, &mut out)?;
    Ok(Samples::new(info.width, info.height, channels as u8, out))
}

pub(crate) fn decode<S: Sample>(data: &[u8], options: &Options) -> Result<Image<S>, Error> {
    let samples = decode_samples(data, options)?;
    let sample = |value: u8| S::from_u16(value.into());
    let opaque = sample(255);
    let data = match samples.channels {
        1 => (samples.data.iter())
            .flat_map(|&gray| [sample(gray), sample(gray), sample(gray), opaque])
            .collect(),
        _ => (samples.data.as_chunks::<3>().0.iter())
            .flat_map(|&[r, g, b]| [sample(r), sample(g), sample(b), opaque])
            .collect(),
    };
    Ok(Image::new(samples.width, samples.height, 8, false, data))
}
