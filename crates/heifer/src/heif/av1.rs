//! AV1 image items (`av01`, the AVIF format), decoded by `heifer-av1-dec`.

#[cfg(feature = "avif")]
mod inner {
    use crate::heif::check_size;
    use crate::picture::{Frame, Frame8, NativeFrame};
    use crate::{Error, Options};
    use heifer_av1_dec::{CodedFrame, ObuType, SamplePlanes, SequenceHeader};
    use heifer_isobmff::boxes::Property;
    use heifer_isobmff::{FourCC, HeifFile, ItemId};
    use std::collections::VecDeque;

    impl From<heifer_av1_dec::Error> for Error {
        fn from(e: heifer_av1_dec::Error) -> Self {
            match e {
                heifer_av1_dec::Error::Unsupported(what) => {
                    Error::Unsupported(format!("AV1 {what}"))
                }
                e => Error::Av1(e),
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
    ) -> Result<NativeFrame, Error> {
        if max_pixels == 0 {
            return Err(Error::LimitExceeded("image exceeds size limit"));
        }
        let max_pixels = crate::heif::coded_pixels(file, id, max_pixels)?;
        let config = file
            .av1_config(id)?
            .ok_or(heifer_isobmff::Error::MissingBox(FourCC(*b"av1C")))?;
        let data = file.item_data(id)?;
        // `a1op`: which version of a layered image to show.
        let operating_point = file.item_properties(id)?.find_map(|p| match p {
            Property::Unknown(FourCC([b'a', b'1', b'o', b'p']), data) => data.first().copied(),
            _ => None,
        });
        let mut frames = heifer_av1_dec::FrameParser::from_config(&config.config_obus)?
            .with_operating_point(usize::from(operating_point.unwrap_or(0)))
            .parse(&data)?;
        // One temporal unit holds at most a frame per layer (4 spatial × 8 temporal); each frame
        // costs a full decode, hidden ones included.
        if frames.len() > 32 {
            return Err(Error::Invalid("AV1 item with more than 32 frames"));
        }
        // No frame follows: without this, the decoder keeps the picture and returns a copy.
        if let Some(last) = frames.last_mut() {
            last.header.refresh_frame_flags = 0;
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

    /// Decodes the samples of an `.avis` track in order.
    pub(crate) struct SampleDecoder {
        decoder: heifer_av1_dec::Decoder,
        /// Keeps the sequence and reference headers across samples.
        parser: heifer_av1_dec::FrameParser,
        max_pixels: u64,
        threads: usize,
        /// What `decode_ahead()` decoded: the last shown picture of each sample, up to an error.
        ready: VecDeque<Result<Option<NativeFrame>, Error>>,
        /// Samples to decode at once next time: few at first, not to delay the first picture.
        batch: usize,
    }

    /// Most samples decoded at once.
    const BATCH: usize = 16;
    /// Most pixels of the pictures decoded at once, that wait to be shown: 16 bits per sample.
    const BATCH_PIXELS: u64 = 1 << 25;

    impl SampleDecoder {
        pub(crate) fn new(
            config_obus: &[u8],
            max_pixels: u64,
            threads: usize,
        ) -> Result<Self, Error> {
            Ok(Self {
                decoder: heifer_av1_dec::Decoder::new()
                    .with_threads(threads)
                    .with_max_pixels(max_pixels),
                parser: heifer_av1_dec::FrameParser::from_config(config_obus)?,
                max_pixels,
                threads,
                ready: VecDeque::new(),
                batch: 1,
            })
        }

        /// The last picture that the next sample, `data`, shows.
        pub(crate) fn decode(&mut self, data: &[u8]) -> Result<Option<NativeFrame>, Error> {
            if self.ready.is_empty() {
                self.decode_batch(&[data]);
            }
            self.ready.pop_front().unwrap_or(Ok(None))
        }

        /// Decodes some of the next `samples` at once, if there are threads for it and none is ready.
        pub(crate) fn decode_ahead<'a>(&mut self, samples: impl Iterator<Item = &'a [u8]>) {
            if self.threads > 1 && self.ready.is_empty() {
                let samples: Vec<_> = samples.take(self.batch).collect();
                self.decode_batch(&samples);
            }
        }

        fn decode_batch(&mut self, samples: &[&[u8]]) {
            let (mut frames, mut ends, mut error) = (Vec::new(), Vec::new(), None);
            let mut largest = 1;
            for data in samples {
                let (parser, start) = (self.parser.clone(), frames.len());
                if let Err(e) = self.parse(data, &mut frames) {
                    error = Some(e);
                    break;
                }
                let sizes = frames[start..].iter().map(|f| pixels(&f.header));
                largest = sizes.fold(largest, u64::max);
                // Larger pictures than those that `batch` was chosen for: the rest is for the next call.
                if !ends.is_empty() && largest * (ends.len() as u64 + 1) > BATCH_PIXELS {
                    self.parser = parser;
                    frames.truncate(start);
                    break;
                }
                ends.push(frames.len());
            }
            let room = BATCH_PIXELS / largest;
            self.batch = (2 * samples.len()).min(BATCH).min(room as usize).max(1);
            let ready = &mut self.ready;
            let (mut ends, mut shown) = (ends.into_iter().peekable(), None);
            let mut end = |at: usize, shown: &mut Option<NativeFrame>| {
                while ends.next_if_eq(&at).is_some() {
                    ready.push_back(Ok(shown.take()));
                }
            };
            end(0, &mut shown);
            let mut coded = frames.iter().enumerate();
            let decoded = self.decoder.decode_ahead(&frames, |picture| {
                let Some((at, frame)) = coded.next() else {
                    return;
                };
                if let Some(picture) = picture {
                    shown = Some(native_picture_to_frame(picture, &frame.sequence));
                }
                end(at + 1, &mut shown);
            });
            if let Some(error) = decoded.err().map(Error::from).or(error) {
                self.ready.push_back(Err(error));
            }
        }

        /// Adds the frames of a sample to `frames`, up to an error.
        fn parse<'a>(
            &mut self,
            data: &'a [u8],
            frames: &mut Vec<CodedFrame<'a>>,
        ) -> Result<(), Error> {
            if self.max_pixels == 0 {
                return Err(Error::LimitExceeded("image exceeds size limit"));
            }
            let sample = self.parser.parse(data)?;
            if sample.len() > 32 {
                return Err(Error::Invalid("AV1 sample with more than 32 frames"));
            }
            for frame in sample {
                let (w, h) = (frame.header.upscaled_width, frame.header.frame_height);
                check_size(w, h, self.max_pixels)?;
                frames.push(frame);
            }
            Ok(())
        }
    }

    fn pixels(header: &heifer_av1_dec::FrameHeader) -> u64 {
        u64::from(header.upscaled_width) * u64::from(header.frame_height)
    }

    /// Converts a decoded AV1 `NativePicture` and its sequence header into `NativeFrame`.
    pub(crate) fn native_picture_to_frame(
        picture: heifer_av1_dec::NativePicture,
        seq: &SequenceHeader,
    ) -> NativeFrame {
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
                NativeFrame::U8(Frame8 {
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
                NativeFrame::U16(Frame {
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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn large_pictures_after_small_ones_are_not_all_kept() {
            // A gray key frame of 4096x4096 made by aomenc.
            let sample = [
                0x12, 0x00, 0x0a, 0x07, 0x1c, 0x2e, 0xff, 0xff, 0xff, 0xf8, 0x54, 0x32, 0x26, 0x18,
                0x3c, 0x00, 0x00, 0x04, 0x00, 0x00, 0x0e, 0x4b, 0xab, 0x9f, 0x38, 0xb3, 0xf8, 0xdb,
                0x0a, 0xe6, 0x1e, 0xf8, 0xcf, 0x4f, 0xb7, 0x10, 0x4b, 0xab, 0x9f, 0x38, 0xb3, 0xf8,
                0xdb, 0x0a, 0xe6, 0x1e, 0xf8, 0xcf, 0x4f, 0xb7, 0x10,
            ];
            let samples = [&sample[..]; 5];
            let mut decoder = SampleDecoder::new(&[], 1 << 24, 2).unwrap();
            decoder.batch = BATCH; // As after small pictures.
            for i in 0..samples.len() {
                decoder.decode_ahead(samples[i..].iter().copied());
                assert!(decoder.ready.len() as u64 <= BATCH_PIXELS >> 24);
                let frame = decoder.decode(samples[i]).unwrap().unwrap();
                let view = frame.as_view();
                assert_eq!((view.width(), view.height()), (4096, 4096));
            }
        }
    }
}

// The stub mirrors the `avif` module surface; callers gate on `feature = "avif"`.
#[cfg(not(feature = "avif"))]
mod inner {
    use heifer_isobmff::{HeifFile, ItemId};

    use crate::Error;

    pub(crate) fn sequence_info(_config_obus: &[u8]) -> Result<Option<(u32, u32, u8, u16)>, Error> {
        Ok(None)
    }

    pub(crate) fn colour(_file: &HeifFile<'_>, _id: ItemId) -> Result<Option<(u16, u16)>, Error> {
        Ok(None)
    }
}

pub(crate) use inner::*;
