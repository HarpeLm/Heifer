//! AV1 image items (`av01`, the AVIF format), decoded by `heifer-av1-dec`.

use crate::hevc::{DecodedFrameView, Frame, Frame8};
use crate::{Error, Options, check_size};
use heifer_av1_dec::{ObuType, SamplePlanes, SequenceHeader};
use heifer_isobmff::{FourCC, HeifFile, ItemId};

impl From<heifer_av1_dec::Error> for Error {
    fn from(e: heifer_av1_dec::Error) -> Self {
        match e {
            heifer_av1_dec::Error::Unsupported(what) => Error::Unsupported(format!("AV1 {what}")),
            e => Error::Av1(e),
        }
    }
}

/// Decoded AV1 planes in their native sample width (`u8` for 8-bit, `u16` for 10/12-bit).
pub(crate) enum Av1Frame {
    U8(Frame8),
    U16(Frame),
}

impl Av1Frame {
    pub(crate) fn as_view(&self) -> DecodedFrameView<'_> {
        match self {
            Self::U8(f) => DecodedFrameView::U8(f, f.full_window()),
            Self::U16(f) => DecodedFrameView::U16(f, f.full_window()),
        }
    }
}

/// Decodes an `av01` item into a frame like the HEVC decoder's, with the colour description of
/// its sequence header.
pub(crate) fn decode_frame(
    file: &HeifFile<'_>,
    id: ItemId,
    options: &Options,
    max_pixels: u64,
) -> Result<Av1Frame, Error> {
    if max_pixels == 0 {
        return Err(Error::Invalid("image exceeds size limit"));
    }
    let max_pixels = crate::coded_pixels(file, id, max_pixels)?;
    let config = file
        .av1_config(id)?
        .ok_or(heifer_isobmff::Error::MissingBox(FourCC(*b"av1C")))?;
    let data = file.item_data(id)?;
    let frames = heifer_av1_dec::frames(&data, &config.config_obus)?;
    // One temporal unit holds at most a frame per layer (4 spatial × 8 temporal); each frame
    // costs a full decode, hidden ones included.
    if frames.len() > 32 {
        return Err(Error::Invalid("AV1 item with more than 32 frames"));
    }
    // An AVIF image item is one temporal unit: layered images hold several frames, and the
    // picture is the last one shown (the highest spatial layer).
    let mut decoder = heifer_av1_dec::Decoder::new()
        .with_threads(options.threads())
        .with_max_pixels(max_pixels);
    let mut shown = None;
    let mut pixels = 0;
    for frame in &frames {
        // Before decoding, so that a huge frame size allocates nothing.
        check_size(
            frame.header.upscaled_width,
            frame.header.frame_height,
            max_pixels,
        )?;
        // A layered image holds a few frames of at most its size.
        pixels += u64::from(frame.header.upscaled_width) * u64::from(frame.header.frame_height);
        if pixels > max_pixels.saturating_mul(4) {
            return Err(Error::Invalid("AV1 item with too many large frames"));
        }
        if let Some(picture) = decoder.decode_native(frame)? {
            shown = Some((picture, frame));
        }
    }
    let (picture, frame) = shown.ok_or(heifer_av1_dec::Error::Invalid("no frame shown"))?;
    Ok(native_picture_to_frame(picture, &frame.sequence))
}

/// Decodes one `.avis` sample into `decoder`, keeping `parser`'s sequence and reference headers
/// across samples, and returning the last shown picture if any.
pub(crate) fn decode_sample(
    decoder: &mut heifer_av1_dec::Decoder,
    parser: &mut heifer_av1_dec::FrameParser,
    data: &[u8],
    max_pixels: u64,
) -> Result<Option<Frame>, Error> {
    if max_pixels == 0 {
        return Err(Error::Invalid("image exceeds size limit"));
    }
    let frames = parser.parse(data)?;
    if frames.len() > 32 {
        return Err(Error::Invalid("AV1 sample with more than 32 frames"));
    }
    let mut shown = None;
    for frame in &frames {
        check_size(
            frame.header.upscaled_width,
            frame.header.frame_height,
            max_pixels,
        )?;
        if let Some(picture) = decoder.decode(frame)? {
            shown = Some(picture_to_frame(picture, &frame.sequence));
        }
    }
    Ok(shown)
}

/// Converts a decoded AV1 `NativePicture` and its sequence header into `Av1Frame`.
pub(crate) fn native_picture_to_frame(
    picture: heifer_av1_dec::NativePicture,
    seq: &SequenceHeader,
) -> Av1Frame {
    let color = &seq.color;
    let plane_count = match &picture.planes {
        SamplePlanes::U8(p) => p.len(),
        SamplePlanes::U16(p) => p.len(),
    };
    let chroma_format = match (plane_count, color.subsampling_x, color.subsampling_y) {
        (1, ..) => 0,
        (_, true, true) => 1,
        (_, true, false) => 2,
        _ => 3,
    };
    let (w, h) = (picture.width, picture.height);
    let (cw, ch) = if chroma_format == 0 {
        (0, 0)
    } else {
        (
            (w + u32::from(color.subsampling_x)) >> u32::from(color.subsampling_x),
            (h + u32::from(color.subsampling_y)) >> u32::from(color.subsampling_y),
        )
    };
    match picture.planes {
        SamplePlanes::U8(planes) => {
            let mut planes = planes.into_iter();
            let mut next = || planes.next().unwrap_or_default();
            Av1Frame::U8(Frame8 {
                widths: [w, cw, cw],
                heights: [h, ch, ch],
                planes: [next(), next(), next()],
                bit_depth: [picture.bit_depth; 2],
                chroma_format,
                full_range: color.full_range,
                matrix_coeffs: color.matrix_coefficients,
            })
        }
        SamplePlanes::U16(planes) => {
            let mut planes = planes.into_iter();
            let mut next = || planes.next().unwrap_or_default();
            Av1Frame::U16(Frame {
                widths: [w, cw, cw],
                heights: [h, ch, ch],
                planes: [next(), next(), next()],
                bit_depth: [picture.bit_depth; 2],
                chroma_format,
                full_range: color.full_range,
                matrix_coeffs: color.matrix_coefficients,
            })
        }
    }
}

/// Converts a decoded AV1 `Picture` and its sequence header into the crate's YUV `Frame`.
pub(crate) fn picture_to_frame(picture: heifer_av1_dec::Picture, seq: &SequenceHeader) -> Frame {
    let color = &seq.color;
    let chroma_format = match (
        picture.planes.len(),
        color.subsampling_x,
        color.subsampling_y,
    ) {
        (1, ..) => 0,
        (_, true, true) => 1,
        (_, true, false) => 2,
        _ => 3,
    };
    let (w, h) = (picture.width, picture.height);
    let (cw, ch) = if chroma_format == 0 {
        (0, 0)
    } else {
        (
            (w + u32::from(color.subsampling_x)) >> u32::from(color.subsampling_x),
            (h + u32::from(color.subsampling_y)) >> u32::from(color.subsampling_y),
        )
    };
    let mut planes = picture.planes.into_iter();
    let mut next = || planes.next().unwrap_or_default();
    Frame {
        widths: [w, cw, cw],
        heights: [h, ch, ch],
        planes: [next(), next(), next()],
        bit_depth: [picture.bit_depth; 2],
        chroma_format,
        full_range: color.full_range,
        matrix_coeffs: color.matrix_coefficients,
    }
}

/// Returns `(max_frame_width, max_frame_height, bit_depth, matrix)` from the first
/// `SequenceHeader` OBU in `config_obus`, if present.
pub(crate) fn sequence_info(config_obus: &[u8]) -> Result<Option<(u32, u32, u8, u16)>, Error> {
    for obu in heifer_av1_dec::obus(config_obus) {
        let obu = obu?;
        if obu.obu_type == ObuType::SequenceHeader {
            let seq = SequenceHeader::parse(obu.payload)?;
            return Ok(Some((
                seq.max_frame_width,
                seq.max_frame_height,
                seq.color.bit_depth,
                u16::from(seq.color.matrix_coefficients),
            )));
        }
    }
    Ok(None)
}

/// The colour primaries and transfer characteristics of an `av01` item's sequence header, when
/// both are specified (not 2, "unspecified").
pub(crate) fn colour(file: &HeifFile<'_>, id: ItemId) -> Result<Option<(u16, u16)>, Error> {
    if file.item(id)?.item_type != FourCC(*b"av01") {
        return Ok(None);
    }
    let Some(config) = file.av1_config(id)? else {
        return Ok(None);
    };
    for obu in heifer_av1_dec::obus(&config.config_obus) {
        let obu = obu?;
        if obu.obu_type == ObuType::SequenceHeader {
            let color = SequenceHeader::parse(obu.payload)?.color;
            let (p, t) = (color.color_primaries, color.transfer_characteristics);
            return Ok((p != 2 && t != 2).then_some((u16::from(p), u16::from(t))));
        }
    }
    Ok(None)
}
