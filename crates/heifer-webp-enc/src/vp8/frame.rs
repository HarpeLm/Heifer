//! Assembly of a key frame: header, modes and token partitions (RFC 6386 §9 and §19).

use heifer_webp_dec::vp8::tables::{COEFF_UPDATE_PROBS, CoeffProbs, DEFAULT_COEFF_PROBS, SubMode};

use super::bool_enc::BoolEncoder;
use super::macroblock::{Luma, MbInfo};
use super::modes::{write_chroma, write_luma, write_sub};
use super::quant::IndexDeltas;
use super::threads::for_each_item;
use super::tokens::{TokenBuffer, code_probs, flat};
use crate::Error;

/// Loop filter parameters of the header (§9.3 and §9.6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FilterParams {
    /// Level of each segment, 0 to 63.
    pub levels: [u8; 4],
}

/// A coded picture, ready to be written.
pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub mb_w: usize,
    /// Quantizer index of each segment.
    pub indices: [i32; 4],
    pub deltas: IndexDeltas,
    pub filter: FilterParams,
    /// The macroblocks use more than the first segment.
    pub segmented: bool,
    /// Macroblocks without coefficients have no tokens, and a flag that says so.
    pub skips: bool,
    pub infos: &'a [MbInfo],
    /// Tokens of each macroblock row.
    pub tokens: &'a [TokenBuffer],
    pub probs: &'a CoeffProbs,
}

/// Largest first partition: its size has 19 bits.
pub const MAX_FIRST_PARTITION: usize = (1 << 19) - 1;
/// Largest token partition but the last: their sizes have 24 bits.
const MAX_PARTITION: usize = (1 << 24) - 1;

/// The payload of the `VP8 ` chunk, or `None` when the first partition, that of the modes, is over
/// `max_first` bytes.
pub fn write(
    frame: &Frame<'_>,
    max_first: usize,
    threads: usize,
) -> Result<Option<Vec<u8>>, Error> {
    let mb_h = frame.tokens.len();
    // Partitions let decoders read tokens on several threads, for a few bytes each.
    let log2_partitions = match frame.infos.len() {
        ..1024 => 0,
        1024..4096 => 1,
        4096..8192 => 2,
        _ => 3u32,
    };
    let count = 1usize << log2_partitions;

    let first = first_partition(frame, log2_partitions);
    if first.len() > max_first {
        return Ok(None);
    }

    let code_probs = code_probs(frame.probs);
    let mut partitions = vec![Vec::new(); count];
    for_each_item(
        partitions.iter_mut().enumerate(),
        threads.min(count),
        |(i, out)| {
            let mut w = BoolEncoder::with_capacity(0);
            for row in (i..mb_h).step_by(count) {
                frame.tokens[row].write(&code_probs, &mut w);
            }
            *out = w.finish();
        },
    );
    let (_, sized) = partitions.split_last().expect("at least one partition");
    if sized.iter().any(|p| p.len() > MAX_PARTITION) {
        return Err(Error::Unsupported("too many coefficients for a VP8 frame"));
    }

    let size = 10 + first.len() + partitions.iter().map(|p| p.len() + 3).sum::<usize>();
    let mut out = Vec::with_capacity(size);
    // Key frame, version 0, shown.
    let tag = 1 << 4 | (first.len() as u32) << 5;
    out.extend_from_slice(&tag.to_le_bytes()[..3]);
    out.extend_from_slice(&[0x9D, 0x01, 0x2A]);
    out.extend_from_slice(&(frame.width as u16).to_le_bytes());
    out.extend_from_slice(&(frame.height as u16).to_le_bytes());
    out.extend_from_slice(&first);
    for p in sized {
        out.extend_from_slice(&(p.len() as u32).to_le_bytes()[..3]);
    }
    for p in &partitions {
        out.extend_from_slice(p);
    }
    Ok(Some(out))
}

/// Probability of a `false` met `zeros` times out of `total`.
fn probability(zeros: usize, total: usize) -> u8 {
    ((zeros * 256 + total / 2) / total.max(1)).clamp(1, 255) as u8
}

fn first_partition(frame: &Frame<'_>, log2_partitions: u32) -> Vec<u8> {
    let mut w = BoolEncoder::with_capacity(frame.infos.len() / 2);
    w.literal(0, 2); // Colour space, and pixels that need clamping.

    let mut segment_probs = [255u8; 3];
    w.literal(u32::from(frame.segmented), 1);
    if frame.segmented {
        let mut counts = [0usize; 4];
        for info in frame.infos {
            counts[usize::from(info.segment & 3)] += 1;
        }
        let [a, b, c, d] = counts;
        segment_probs = [
            probability(a + b, a + b + c + d),
            probability(a, a + b),
            probability(c, c + d),
        ];
        w.literal(0b11, 2); // Both the map and the parameters follow.
        w.literal(1, 1); // Values, not differences.
        for index in frame.indices {
            w.optional_signed(index, 7);
        }
        for level in frame.filter.levels {
            w.optional_signed(i32::from(level), 6);
        }
        for p in segment_probs {
            w.literal(u32::from(p != 255), 1);
            if p != 255 {
                w.literal(u32::from(p), 8);
            }
        }
    }

    w.literal(0, 1); // Normal loop filter.
    // Decoders skip the filter altogether when this level is 0, whatever the segments say.
    let level = if frame.segmented {
        frame.filter.levels.into_iter().max().unwrap_or(0)
    } else {
        frame.filter.levels[0]
    };
    w.literal(u32::from(level), 6);
    w.literal(0, 3); // Sharpness: any other one is worse.
    w.literal(0, 1); // No level differences between modes.
    w.literal(log2_partitions, 2);
    w.literal(frame.indices[0] as u32, 7);
    // First-order DC, second-order DC and AC, chroma DC and AC.
    for delta in [0, 0, frame.deltas.y2_ac, frame.deltas.uv_dc, 0] {
        w.optional_signed(delta, 4);
    }
    w.literal(0, 1); // Probabilities need not be kept: there is no other frame.
    for ((&p, &default), &update) in flat(frame.probs)
        .iter()
        .zip(flat(&DEFAULT_COEFF_PROBS))
        .zip(flat(&COEFF_UPDATE_PROBS))
    {
        w.put(p != default, update);
        if p != default {
            w.literal(u32::from(p), 8);
        }
    }

    let skipped = frame.infos.iter().filter(|i| i.skip).count();
    let skip_prob = probability(frame.infos.len() - skipped, frame.infos.len());
    w.literal(u32::from(frame.skips), 1);
    if frame.skips {
        w.literal(u32::from(skip_prob), 8);
    }

    let mut above = vec![[0usize; 4]; frame.mb_w];
    for row in frame.infos.chunks_exact(frame.mb_w) {
        let mut left = [0usize; 4];
        for (info, above) in row.iter().zip(&mut above) {
            if frame.segmented {
                let s = info.segment;
                w.put(s >= 2, segment_probs[0]);
                w.put(s & 1 != 0, segment_probs[1 + usize::from(s >= 2)]);
            }
            if frame.skips {
                w.put(info.skip, skip_prob);
            }
            match &info.luma {
                Luma::Whole(mode) => {
                    write_luma(&mut w, Some(*mode));
                    *above = [mode.as_sub_mode() as usize; 4];
                    left = *above;
                }
                Luma::Split(modes) => {
                    write_luma(&mut w, None);
                    for (row, left) in modes.chunks_exact(4).zip(&mut left) {
                        for (&mode, above) in row.iter().zip(above.iter_mut()) {
                            write_sub(&mut w, mode, *above, *left);
                            *above = mode as usize;
                            *left = mode as usize;
                        }
                    }
                }
            }
            write_chroma(&mut w, info.chroma);
        }
    }
    w.finish()
}

const _: () = assert!(
    SubMode::Dc as usize == 0,
    "4x4 modes outside the picture are DC"
);
