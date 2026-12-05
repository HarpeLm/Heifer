//! Encoding of AVIF files: the image as one `av01` item (AV1 codes pictures of up to 65536
//! pixels a side, so no grid is needed), its alpha plane as a monochrome auxiliary `av01` item.

use heifer_av1_enc::encoder::{
    ChromaFormat, EncodedImage, EncoderConfig, Planes, encode_image as encode_av1,
};
use heifer_isobmff::ItemId;
use heifer_isobmff::boxes::Av1Config;
use heifer_isobmff::writer::{Av1ImageSpec, HeifWriter};

use super::{COLOR, EncodeFormat, EncodeOptions, Source, ycbcr_planes};
use crate::Error;

impl EncodeOptions {
    /// AV1 quantizer index for the quality: 100 → 1, 80 → 51, 50 → 128, 0 → 255.
    fn q_index(&self) -> u8 {
        let q = u32::from(self.quality.min(100));
        ((100 - q) * 255).div_ceil(100).max(1) as u8
    }
}

fn av1_config(picture: &EncodedImage) -> Av1Config {
    Av1Config::new(
        picture.profile,
        picture.level_idx,
        picture.bit_depth,
        picture.monochrome,
        picture.subsampling_x,
        picture.subsampling_y,
        picture.sequence_header.clone(),
    )
}

/// Encodes the pixels into `writer` as an AVIF image; returns the image's ID. `icc`, if given,
/// is attached to the image and replaces the `nclx` colour information.
pub(super) fn encode_image<F: Fn(usize) -> [u16; 4] + Sync>(
    source: &Source<F>,
    has_alpha: bool,
    icc: Option<&[u8]>,
    options: &EncodeOptions,
    format: EncodeFormat,
    writer: &mut HeifWriter,
) -> Result<ItemId, Error> {
    let chroma_format = match format {
        EncodeFormat::Ycbcr420 => ChromaFormat::Yuv420,
        EncodeFormat::Ycbcr444 => ChromaFormat::Yuv444,
        _ => return Err(Error::Unsupported(format!("AVIF encoding in {format:?}"))),
    };
    let (width, height) = (source.width, source.height);
    let (w, h) = (width as usize, height as usize);
    let at = |x: usize, y: usize| (source.pixel)(y * w + x);
    let bit_depth = source.bit_depth;
    let (y, cb, cr) = ycbcr_planes(&at, w, h, bit_depth, format);
    let q_index = options.q_index();
    // BT.601 full range in sRGB, as the `nclx` says; with an ICC profile, its colour space.
    let colour = if icc.is_some() { (2, 2, 6) } else { (1, 13, 6) };
    let config = EncoderConfig::default()
        .with_base_q_idx(q_index)
        .with_full_range(true)
        .with_colour(colour)
        .with_chroma_format(chroma_format)
        // `ycbcr_planes` puts 4:2:0 chroma samples on the even luma rows and columns.
        .with_chroma_sample_position(2);
    let planes = Planes {
        y: &y,
        chroma: Some((&cb, &cr)),
        bit_depth,
    };
    let picture = encode_av1(width, height, planes, &config)?;
    let mut av1c = av1_config(&picture);
    if chroma_format == ChromaFormat::Yuv420 {
        av1c.chroma_sample_position = 2;
    }
    let mut spec = Av1ImageSpec::new(width, height, av1c, &picture.data);
    spec.color = icc.is_none().then_some(COLOR);
    let image = writer.add_av1_image(&spec);
    if let Some(icc) = icc {
        writer.add_icc_profile(image, icc);
    }
    if has_alpha {
        let a: Vec<u16> = (0..w * h).map(|i| (source.pixel)(i)[3]).collect();
        // Alpha edges are visible: code the alpha plane a little better.
        let config = EncoderConfig::default()
            .with_base_q_idx(q_index.saturating_sub(16).max(1))
            .with_chroma_format(ChromaFormat::Monochrome)
            .with_full_range(true);
        let planes = Planes {
            y: &a,
            chroma: None,
            bit_depth,
        };
        let alpha = encode_av1(width, height, planes, &config)?;
        writer.add_av1_alpha(
            image,
            &Av1ImageSpec::new(width, height, av1_config(&alpha), &alpha.data),
        );
    }
    Ok(image)
}
