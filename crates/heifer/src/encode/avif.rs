//! Encoding of AVIF files: the image as one `av01` item (AV1 codes pictures of up to 65536
//! pixels a side, so no grid is needed), its alpha plane as a monochrome auxiliary `av01` item.

use heifer_av1_enc::encoder::{
    ChromaFormat, EncodedImage, EncoderConfig, Planes, SequenceEncoder, SpeedPreset,
    encode_image as encode_av1,
};
use heifer_isobmff::ItemId;
use heifer_isobmff::boxes::Av1Config;
use heifer_isobmff::writer::{Av1ImageSpec, HeifWriter, SequenceTrack};

use super::{
    COLOR, COLOR_GBR, EncodeFormat, EncodeOptions, EncodeSpeed, SEQUENCE_TIMESCALE, Source,
    gbr_planes, one_by_one, rgba_at, ycbcr_planes_with_matrix,
};
use crate::{Error, Image};

impl EncodeOptions {
    /// AV1 quantizer index for the quality: 100 → 1, 80 → 51, 50 → 128, 0 → 255.
    fn q_index(&self) -> u8 {
        let q = u32::from(self.quality.min(100));
        ((100 - q) * 255).div_ceil(100).max(1) as u8
    }

    fn av1_speed(&self) -> SpeedPreset {
        match self.speed {
            EncodeSpeed::Fast | EncodeSpeed::Fastest => SpeedPreset::Fast,
            EncodeSpeed::Medium => SpeedPreset::Medium,
            EncodeSpeed::Thorough => SpeedPreset::Thorough,
            EncodeSpeed::Slow => SpeedPreset::Slow,
        }
    }
}

fn av1_config(picture: &EncodedImage, chroma_format: ChromaFormat) -> Av1Config {
    let mut cfg = Av1Config::new(
        picture.profile,
        picture.level_idx,
        picture.bit_depth,
        picture.monochrome,
        picture.subsampling_x,
        picture.subsampling_y,
        picture.sequence_header.clone(),
    );
    if chroma_format == ChromaFormat::Yuv420 {
        cfg.chroma_sample_position = 2;
    }
    cfg
}

fn chroma_and_q(format: EncodeFormat, options: &EncodeOptions) -> (bool, ChromaFormat, u8) {
    let lossless = format == EncodeFormat::Lossless;
    let chroma_format = match format {
        EncodeFormat::Ycbcr420 => ChromaFormat::Yuv420,
        EncodeFormat::Ycbcr422 => ChromaFormat::Yuv422,
        EncodeFormat::Ycbcr444 | EncodeFormat::Lossless => ChromaFormat::Yuv444,
    };
    let q_index = if lossless { 0 } else { options.q_index() };
    (lossless, chroma_format, q_index)
}

fn color_encoder_config(
    chroma_format: ChromaFormat,
    q_index: u8,
    lossless: bool,
    icc: Option<&[u8]>,
    options: &EncodeOptions,
    threads: usize,
) -> EncoderConfig {
    // Identity GBR matrix for lossless; otherwise BT.601 full range in sRGB (or ICC profile).
    let (p, t, m) = options.nclx.unwrap_or((1, 13, 6));
    let colour = if lossless {
        (p, t, 0)
    } else if icc.is_some() {
        (2, 2, m)
    } else {
        (p, t, m)
    };
    EncoderConfig::default()
        .with_base_q_idx(q_index)
        .with_full_range(true)
        .with_colour((colour.0 as u8, colour.1 as u8, colour.2 as u8))
        .with_chroma_format(chroma_format)
        .with_speed(options.av1_speed())
        .with_threads(threads)
        // `ycbcr_planes` puts 4:2:0 chroma samples on the even luma rows and columns.
        .with_chroma_sample_position(2)
}

fn alpha_encoder_config(
    lossless: bool,
    q_index: u8,
    options: &EncodeOptions,
    threads: usize,
) -> EncoderConfig {
    // Alpha edges are visible: code the alpha plane a little better (lossless when requested).
    let alpha_q = if lossless {
        0
    } else {
        q_index.saturating_sub(16).max(1)
    };
    EncoderConfig::default()
        .with_base_q_idx(alpha_q)
        .with_chroma_format(ChromaFormat::Monochrome)
        .with_full_range(true)
        .with_speed(options.av1_speed())
        .with_threads(threads)
}

fn color_info(lossless: bool, options: &EncodeOptions) -> heifer_isobmff::boxes::ColorInfo {
    if let Some((p, t, m)) = options.nclx {
        heifer_isobmff::boxes::ColorInfo::Nclx {
            primaries: p,
            transfer: t,
            matrix: if lossless { 0 } else { m },
            full_range: true,
        }
    } else if lossless {
        COLOR_GBR
    } else {
        COLOR
    }
}

/// An AVIF image coded by [`code_image`], not yet written.
pub(super) struct Coded {
    width: u32,
    height: u32,
    lossless: bool,
    chroma_format: ChromaFormat,
    picture: EncodedImage,
    alpha: Option<EncodedImage>,
}

/// Codes the pixels as an AVIF image and its alpha plane, for [`add_image`]. `icc`, if given,
/// replaces the `nclx` colour information.
pub(super) fn code_image<F: Fn(usize, &mut [[u16; 4]]) + Sync>(
    source: &Source<F>,
    has_alpha: bool,
    icc: Option<&[u8]>,
    options: &EncodeOptions,
    format: EncodeFormat,
) -> Result<Coded, Error> {
    let (lossless, chroma_format, q_index) = chroma_and_q(format, options);
    let (width, height) = (source.width, source.height);
    let (w, h) = (width as usize, height as usize);
    let at = |x: usize, y: usize| source.pixel(y * w + x);
    let bit_depth = source.bit_depth;
    let matrix = if lossless {
        0
    } else {
        options.nclx.map_or(6, |(_, _, m)| m)
    };
    let (y, cb, cr) = if lossless {
        gbr_planes(&at, w, h)
    } else {
        ycbcr_planes_with_matrix(source, (0, 0), (w, h), format, matrix, options.threads())
    };
    let config = color_encoder_config(
        chroma_format,
        q_index,
        lossless,
        icc,
        options,
        options.threads(),
    );
    let planes = Planes {
        y: &y,
        chroma: Some((&cb, &cr)),
        bit_depth,
    };
    let picture = encode_av1(width, height, planes, &config)?;
    let alpha = if has_alpha {
        let a: Vec<u16> = (0..w * h).map(|i| source.pixel(i)[3]).collect();
        let config = alpha_encoder_config(lossless, q_index, options, options.threads());
        let planes = Planes {
            y: &a,
            chroma: None,
            bit_depth,
        };
        Some(encode_av1(width, height, planes, &config)?)
    } else {
        None
    };
    Ok(Coded {
        width,
        height,
        lossless,
        chroma_format,
        picture,
        alpha,
    })
}

/// Writes an image coded by [`code_image`] into `writer`; returns the image's ID. `icc`, if
/// given, is attached to the image.
pub(super) fn add_image(
    writer: &mut HeifWriter,
    coded: &Coded,
    icc: Option<&[u8]>,
    options: &EncodeOptions,
) -> ItemId {
    let (width, height) = (coded.width, coded.height);
    let mut spec = Av1ImageSpec::new(
        width,
        height,
        av1_config(&coded.picture, coded.chroma_format),
        &coded.picture.data,
    );
    spec.color = icc.is_none().then(|| color_info(coded.lossless, options));
    let image = writer.add_av1_image(&spec);
    if let Some(icc) = icc {
        writer.add_icc_profile(image, icc);
    }
    if let Some(alpha) = &coded.alpha {
        writer.add_av1_alpha(
            image,
            &Av1ImageSpec::new(
                width,
                height,
                av1_config(alpha, ChromaFormat::Monochrome),
                &alpha.data,
            ),
        );
    }
    image
}

/// Encodes a hidden monochrome 8-bit image (e.g. an HDR gain map) into `writer` as AV1.
#[cfg(feature = "hdr")]
pub(super) fn encode_monochrome(
    writer: &mut HeifWriter,
    width: u32,
    height: u32,
    map: &[u8],
    options: &EncodeOptions,
) -> Result<ItemId, Error> {
    let y: Vec<u16> = map.iter().copied().map(u16::from).collect();
    let config = EncoderConfig::default()
        .with_base_q_idx(options.q_index())
        .with_chroma_format(ChromaFormat::Monochrome)
        .with_full_range(true)
        .with_speed(options.av1_speed())
        .with_threads(options.threads());
    let planes = Planes {
        y: &y,
        chroma: None,
        bit_depth: 8,
    };
    let picture = encode_av1(width, height, planes, &config)?;
    let mut spec = Av1ImageSpec::new(
        width,
        height,
        av1_config(&picture, ChromaFormat::Monochrome),
        &picture.data,
    );
    spec.hidden = true;
    Ok(writer.add_av1_image(&spec))
}

/// Encodes `frames` into a `SequenceTrack` (`av01`) and attaches it (with optional alpha) to
/// a fresh `HeifWriter`, aliasing the primary still item to sample 0 so the first keyframe is
/// stored once.
pub(super) fn encode_sequence(
    frames: &[Image],
    durations: &[f64],
    bit_depth: u8,
    has_alpha: bool,
    src_max: u32,
    options: &EncodeOptions,
) -> Result<Vec<u8>, Error> {
    let (width, height) = (frames[0].width, frames[0].height);
    let (w, h) = (width as usize, height as usize);
    let (lossless, chroma_format, q_index) = chroma_and_q(options.format, options);
    let kf_interval = options.sequence_keyframe_interval().max(1);
    let gops: Vec<&[Image]> = frames.chunks(kf_interval).collect();
    let outer_threads = options.threads().clamp(1, gops.len().max(1));
    let inner_threads = if outer_threads > 1 && gops.len() > 1 {
        (options.threads() / outer_threads).max(1)
    } else {
        options.threads()
    };
    let color_cfg = color_encoder_config(
        chroma_format,
        q_index,
        lossless,
        None,
        options,
        inner_threads,
    );
    let alpha_cfg = alpha_encoder_config(lossless, q_index, options, inner_threads);
    let target_max = (1u32 << bit_depth) - 1;
    let scale = |v: u16| ((u32::from(v) * target_max + src_max / 2) / src_max) as u16;
    let pixel_at = |frame: &Image, i: usize| {
        let p = rgba_at(frame, i);
        let a = if frame.has_alpha {
            scale(p[3])
        } else {
            target_max as u16
        };
        [scale(p[0]), scale(p[1]), scale(p[2]), a]
    };

    type CodedPair = (EncodedImage, Option<EncodedImage>);
    let encode_gop = |gop: &[Image]| -> Result<Vec<CodedPair>, Error> {
        let color_planes: Vec<(Vec<u16>, Vec<u16>, Vec<u16>)> = gop
            .iter()
            .map(|frame| {
                let at = |x: usize, y: usize| pixel_at(frame, y * w + x);
                if lossless {
                    gbr_planes(&at, w, h)
                } else {
                    let matrix = options.nclx.map_or(6, |(_, _, m)| m);
                    let source = Source {
                        width: w as u32,
                        height: h as u32,
                        bit_depth,
                        pixels: one_by_one(|i| pixel_at(frame, i)),
                    };
                    ycbcr_planes_with_matrix(&source, (0, 0), (w, h), options.format, matrix, 1)
                }
            })
            .collect();
        let alpha_planes: Vec<Vec<u16>> = if has_alpha {
            gop.iter()
                .map(|frame| (0..w * h).map(|i| pixel_at(frame, i)[3]).collect())
                .collect()
        } else {
            Vec::new()
        };

        let color_slices: Vec<Planes<'_>> = color_planes
            .iter()
            .map(|(y, cb, cr)| Planes {
                y,
                chroma: Some((cb, cr)),
                bit_depth,
            })
            .collect();
        let alpha_slices: Vec<Planes<'_>> = alpha_planes
            .iter()
            .map(|a| Planes {
                y: a,
                chroma: None,
                bit_depth,
            })
            .collect();

        let (color_imgs, alpha_imgs) =
            if has_alpha && inner_threads >= 2 && !cfg!(target_arch = "wasm32") {
                let half = (inner_threads / 2).max(1);
                let c_cfg = color_cfg.with_threads(half);
                let a_cfg = alpha_cfg.with_threads(half);
                let (cres, ares) = std::thread::scope(|scope| {
                    let ch = scope.spawn(|| {
                        SequenceEncoder::new(width, height, c_cfg)
                            .with_keyframe_interval(kf_interval)
                            .encode_gop(&color_slices)
                    });
                    let ah = scope.spawn(|| {
                        SequenceEncoder::new(width, height, a_cfg)
                            .with_keyframe_interval(kf_interval)
                            .encode_gop(&alpha_slices)
                    });
                    (
                        ch.join().expect("color GOP thread panicked"),
                        ah.join().expect("alpha GOP thread panicked"),
                    )
                });
                (cres?, Some(ares?))
            } else {
                let color_imgs = SequenceEncoder::new(width, height, color_cfg)
                    .with_keyframe_interval(kf_interval)
                    .encode_gop(&color_slices)?;
                let alpha_imgs = if has_alpha {
                    Some(
                        SequenceEncoder::new(width, height, alpha_cfg)
                            .with_keyframe_interval(kf_interval)
                            .encode_gop(&alpha_slices)?,
                    )
                } else {
                    None
                };
                (color_imgs, alpha_imgs)
            };

        let out = match alpha_imgs {
            Some(alphas) => color_imgs
                .into_iter()
                .zip(alphas)
                .map(|(c, a)| (c, Some(a)))
                .collect(),
            None => color_imgs.into_iter().map(|c| (c, None)).collect(),
        };
        Ok(out)
    };

    let coded: Vec<CodedPair> = if outer_threads <= 1 || gops.len() <= 1 {
        let mut all = Vec::with_capacity(frames.len());
        for gop in gops {
            all.extend(encode_gop(gop)?);
        }
        all
    } else {
        let per_thread = gops.len().div_ceil(outer_threads);
        let encode_gop = &encode_gop;
        let results: Vec<Result<Vec<CodedPair>, Error>> = std::thread::scope(|scope| {
            let handles: Vec<_> = gops
                .chunks(per_thread)
                .map(|chunk| {
                    scope.spawn(move || {
                        let mut out = Vec::new();
                        for gop in chunk {
                            out.extend(encode_gop(gop)?);
                        }
                        Ok(out)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("encoding thread panicked"))
                .collect()
        });
        let mut all = Vec::with_capacity(frames.len());
        for res in results {
            all.extend(res?);
        }
        all
    };

    let build_track = |imgs: Vec<EncodedImage>,
                       fmt: ChromaFormat|
     -> Result<SequenceTrack, Error> {
        let first_hdr = &imgs[0].sequence_header;
        if imgs.iter().any(|img| &img.sequence_header != first_hdr) {
            return Err(Error::Invalid(
                "frames coded with different sequence headers",
            ));
        }
        let mut track =
            SequenceTrack::new_av1(width, height, SEQUENCE_TIMESCALE, av1_config(&imgs[0], fmt));
        for (img, &duration) in imgs.iter().zip(durations) {
            let ticks = (duration * f64::from(SEQUENCE_TIMESCALE))
                .round()
                .min(f64::from(u32::MAX)) as u32;
            let sample = if img.is_keyframe {
                &img.data
            } else {
                &img.frame_data
            };
            track.add_av1_sample(sample, ticks, img.is_keyframe);
        }
        Ok(track)
    };

    let mut writer = HeifWriter::new();
    let mut primary_spec = Av1ImageSpec::new(
        width,
        height,
        av1_config(&coded[0].0, chroma_format),
        &coded[0].0.data,
    );
    primary_spec.color = Some(color_info(lossless, options));
    let alpha_spec = coded[0].1.as_ref().map(|a| {
        Av1ImageSpec::new(
            width,
            height,
            av1_config(a, ChromaFormat::Monochrome),
            &a.data,
        )
    });
    writer.add_av1_sequence_primary(&primary_spec, alpha_spec.as_ref());

    let mut track = build_track(
        coded.iter().map(|(c, _)| c.clone()).collect(),
        chroma_format,
    )?;
    if has_alpha {
        let alpha_track = build_track(
            coded
                .into_iter()
                .map(|(_, a)| a.expect("alpha coded for every frame"))
                .collect(),
            ChromaFormat::Monochrome,
        )?;
        track.set_alpha(alpha_track);
    }
    writer.set_sequence(track);
    Ok(writer.finish())
}
