//! HEVC videos made of several layers: the second one holds the transparency of the pictures
//! (`hevc_alpha.mov` of Apple devices), or what the other eye sees (MV-HEVC, spatial videos).

use heifer_hevc_dec::decoder::DecodedFrame;
use heifer_hevc_dec::{AlphaChannelInfo, Error, LayerFrame, SequenceDecoder};
use heifer_isobmff::track::Track;

use crate::color::NativeFrame;
use crate::hevc::{DecodeOptions, Frame};
use crate::sequence::{Eye, Layers, Pictures};

/// What the layers of `track` hold, from its parameter sets.
pub(crate) fn layers_of(track: &Track) -> Layers {
    let mut decoder = SequenceDecoder::new(DecodeOptions::new());
    let read = track.hevc_config.as_ref().is_some_and(|config| {
        heifer_isobmff::hevc_annex_b(config, &[])
            .is_ok_and(|sets| decoder.add_parameter_sets(&sets).is_ok())
    });
    // Decoding tells what is wrong with them.
    if !read {
        return Layers::default();
    }
    let ids = decoder.view_ids();
    let views = decoder.view_layers();
    let eye = |(i, layer): (usize, &u8)| {
        let left = match (decoder.stereo_view_ids(), track.eyes_reversed) {
            (Some((left, right)), _) => {
                let &(_, view) = ids.iter().find(|(id, _)| id == layer)?;
                (view == left || view == right).then_some(view == left)?
            }
            (None, Some(reversed)) if views.len() == 2 => (i == 0) != reversed,
            _ => return None,
        };
        Some(if left { Eye::Left } else { Eye::Right })
    };
    Layers {
        alpha: decoder.alpha_layer().is_some(),
        views: views.iter().enumerate().map(eye).collect(),
    }
}

/// Decodes the pictures of a sample, `None` for one to skip. Without `views`, only the base layer
/// is decoded, and its alpha plane if it has one.
pub(crate) fn decode_sample(
    decoder: &mut SequenceDecoder,
    stream: &[u8],
    views: bool,
) -> Result<Option<Pictures>, Error> {
    let alpha = decoder.alpha_layer();
    let views = if views {
        decoder.view_layers()
    } else {
        Vec::new()
    };
    if alpha.is_none() && views.len() < 2 {
        let frame = decoder.decode_native_or_skip(stream)?;
        return Ok(frame.map(|frame| {
            Pictures::new(match frame {
                DecodedFrame::U8(frame) => NativeFrame::U8(frame),
                DecodedFrame::U16(frame) => NativeFrame::U16(frame),
            })
        }));
    }
    let mut layers = decoder.decode_layers(stream)?;
    if layers.is_empty() {
        return Ok(None);
    }
    let mut take = |layer: u8| {
        let at = layers
            .iter()
            .position(|f: &LayerFrame| f.layer_id == layer)?;
        Some(layers.swap_remove(at).frame)
    };
    let missing = Error::Invalid("a layer is missing from the picture");
    let mut pictures = Pictures::new(NativeFrame::U16(take(0).ok_or(missing.clone())?));
    if let Some(mut plane) = alpha.and_then(&mut take) {
        if let Some(info) = decoder.alpha_channel_info() {
            pictures.premultiplied = info.premultiplied;
            stretch_alpha(&mut plane, info);
        }
        pictures.alpha = Some(NativeFrame::U16(plane));
    }
    for &layer in views.iter().skip(1) {
        let view = take(layer).ok_or(missing.clone())?;
        pictures.views.push(NativeFrame::U16(view));
    }
    Ok(Some(pictures))
}

/// Gives the samples of an alpha plane the values from 0, transparent, to the largest one, opaque.
fn stretch_alpha(plane: &mut Frame, info: AlphaChannelInfo) {
    let max = (1i64 << plane.bit_depth[0]) - 1;
    let (transparent, opaque) = (i64::from(info.transparent), i64::from(info.opaque));
    if info.bit_depth != plane.bit_depth[0] || transparent == opaque {
        return;
    }
    plane.full_range = true;
    if (transparent, opaque) == (0, max) && !info.increment {
        return;
    }
    let range = opaque - transparent;
    for v in &mut plane.planes[0] {
        let sample = i64::from(*v);
        let sample = sample + i64::from(info.increment && sample > transparent.min(opaque));
        // Rounded to the nearest, whatever the sign of the range.
        let scaled = ((sample - transparent) * max * 2 + range) / (range * 2);
        *v = scaled.clamp(0, max) as u16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_samples_are_stretched_to_the_whole_range() {
        // An alpha channel information message, on 8 bits.
        let stretched = |payload: [u8; 4]| {
            let mut decoder = SequenceDecoder::new(DecodeOptions::new());
            let message = [&[0, 0, 1, 0x4e, 1, 165, 4], &payload[..], &[0x80]].concat();
            decoder.add_parameter_sets(&message).unwrap();
            let samples = vec![0, 16, 126, 235, 255];
            let mut plane = Frame {
                widths: [5, 0, 0],
                heights: [1, 0, 0],
                planes: [samples, vec![], vec![]],
                bit_depth: [8; 2],
                chroma_format: 0,
                full_range: false,
                matrix_coeffs: 2,
            };
            stretch_alpha(&mut plane, decoder.alpha_channel_info().unwrap());
            assert!(plane.full_range);
            plane.planes[0].clone()
        };
        // From 0 to 255, from 16 to 235, from 255 to 0, and from 0 to 256 without the value 1.
        assert_eq!(stretched([0, 0, 0x7f, 0x80]), [0, 16, 126, 235, 255]);
        assert_eq!(stretched([0, 0x10, 0x75, 0x80]), [0, 0, 128, 255, 255]);
        assert_eq!(stretched([0, 0xff, 0, 0]), [255, 239, 129, 20, 0]);
        assert_eq!(stretched([0, 0, 0x80, 0x40]), [0, 17, 127, 235, 255]);
    }
}
