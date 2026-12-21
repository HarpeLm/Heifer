//! Frame header of a key frame (RFC 6386 §9).

use super::bool_reader::BoolReader;
use super::tables::{AC_QUANT, COEFF_BANDS, COEFF_UPDATE_PROBS, DC_QUANT, DEFAULT_COEFF_PROBS};
use crate::Error;

/// Token probabilities by block type, then by coefficient position rather than by band; the last
/// position is never read from, it stands after the 16th coefficient.
pub(super) type PositionProbs = [[[u8; 11]; 3]; 17];

/// Dequantization factors of a segment: DC, then AC.
#[derive(Clone, Copy, Default)]
pub(super) struct Quantizer {
    pub(super) luma: [i32; 2],
    /// Second-order luma block, the DC coefficients of the others.
    pub(super) luma_dc: [i32; 2],
    pub(super) chroma: [i32; 2],
}

/// Loop filter thresholds of a macroblock.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) struct FilterStrength {
    /// Edge limit inside the macroblock; its outer edges add 4. 0 turns the filter off.
    pub(super) limit: u8,
    pub(super) interior: u8,
    pub(super) high_variance: u8,
}

pub(super) struct Header<'a> {
    pub(super) width: usize,
    pub(super) height: usize,
    /// Probabilities of the segment tree, when macroblocks carry their segment.
    pub(super) segment_probs: Option<[u8; 3]>,
    pub(super) simple_filter: bool,
    /// By segment, then whether the macroblock uses 4×4 prediction.
    pub(super) filters: [[FilterStrength; 2]; 4],
    pub(super) quantizers: [Quantizer; 4],
    pub(super) probs: Box<[PositionProbs; 4]>,
    /// Probability that a macroblock has coefficients, when macroblocks carry a skip flag.
    pub(super) skip_prob: Option<u8>,
    /// First partition, after the header: the modes.
    pub(super) modes: BoolReader<'a>,
    /// Token partitions: 1, 2, 4 or 8.
    pub(super) tokens: Vec<BoolReader<'a>>,
}

impl<'a> Header<'a> {
    pub(super) fn parse(data: &'a [u8], max_pixels: u64) -> Result<Self, Error> {
        let (start, rest) = data.split_first_chunk::<10>().ok_or(Error::UnexpectedEof)?;
        let tag = u32::from_le_bytes([start[0], start[1], start[2], 0]);
        if tag & 1 != 0 {
            return Err(Error::Invalid("the VP8 frame is not a key frame"));
        }
        if (tag >> 1) & 7 > 3 {
            return Err(Error::Invalid("unknown VP8 profile"));
        }
        if (tag >> 4) & 1 == 0 {
            return Err(Error::Invalid("the VP8 frame is not shown"));
        }
        if start[3..6] != [0x9d, 0x01, 0x2a] {
            return Err(Error::Invalid("bad VP8 start code"));
        }
        // The two high bits ask the player to scale the picture: libwebp ignores them too.
        let size = |at: usize| usize::from(u16::from_le_bytes([start[at], start[at + 1]]) & 0x3fff);
        let (width, height) = (size(6), size(8));
        if width == 0 || height == 0 {
            return Err(Error::Invalid("empty VP8 picture"));
        }
        if width as u64 * height as u64 > max_pixels {
            return Err(Error::TooLarge);
        }
        let (first, rest) = rest
            .split_at_checked((tag >> 5) as usize)
            .ok_or(Error::UnexpectedEof)?;
        let mut r = BoolReader::new(first);
        // Colour space, and whether the encoder promises that no pixel needs clamping.
        r.literal(2);

        let segments = Segments::parse(&mut r);
        let (simple_filter, filters) = parse_filters(&mut r, &segments);
        let tokens = split_partitions(rest, 1 << r.literal(2))?;
        let quantizers = parse_quantizers(&mut r, &segments);
        // Whether later frames keep the probabilities: there are none.
        r.flag();
        let mut probs = DEFAULT_COEFF_PROBS;
        for (probs, updates) in (probs.as_flattened_mut().as_flattened_mut().iter_mut())
            .zip(COEFF_UPDATE_PROBS.as_flattened().as_flattened())
        {
            for (prob, &update) in probs.iter_mut().zip(updates) {
                if r.bool(update) {
                    *prob = r.literal(8);
                }
            }
        }
        let probs = Box::new(probs.map(|bands| {
            std::array::from_fn(|i| bands[usize::from(*COEFF_BANDS.get(i).unwrap_or(&0))])
        }));
        let skip_prob = r.flag().then(|| r.literal(8));
        if r.past_end() {
            return Err(Error::UnexpectedEof);
        }
        Ok(Self {
            width,
            height,
            segment_probs: segments.map_probs,
            simple_filter,
            filters,
            quantizers,
            probs,
            skip_prob,
            modes: r,
            tokens,
        })
    }
}

/// Segment-based adjustments (§9.3).
#[derive(Default)]
struct Segments {
    enabled: bool,
    map_probs: Option<[u8; 3]>,
    /// Whether the values below replace those of the frame instead of being added to them.
    absolute: bool,
    quantizers: [i32; 4],
    filter_levels: [i32; 4],
}

impl Segments {
    fn parse(r: &mut BoolReader<'_>) -> Self {
        let mut s = Self {
            enabled: r.flag(),
            // Without values, segments use zeros. No encoder is known to do that; in libwebp these
            // replace the values of the frame.
            absolute: true,
            ..Self::default()
        };
        if !s.enabled {
            return s;
        }
        let update_map = r.flag();
        if r.flag() {
            s.absolute = r.flag();
            s.quantizers = std::array::from_fn(|_| r.optional_signed(7));
            s.filter_levels = std::array::from_fn(|_| r.optional_signed(6));
        }
        if update_map {
            s.map_probs = Some(std::array::from_fn(|_| {
                if r.flag() { r.literal(8) } else { 255 }
            }));
        }
        s
    }

    /// The value of each segment, from those of the segments and that of the frame.
    fn resolve(&self, segments: [i32; 4], frame: i32) -> [i32; 4] {
        segments.map(|v| match (self.enabled, self.absolute) {
            (false, _) => frame,
            (true, true) => v,
            (true, false) => frame + v,
        })
    }
}

/// Loop filter type and levels (§9.6), turned into thresholds (§15.2 to §15.4).
fn parse_filters(r: &mut BoolReader<'_>, segments: &Segments) -> (bool, [[FilterStrength; 2]; 4]) {
    let simple = r.flag();
    let frame_level = i32::from(r.literal(6));
    let sharpness = i32::from(r.literal(3));
    let (mut intra_delta, mut sub_block_delta) = (0, 0);
    if r.flag() && r.flag() {
        // By reference frame, then by prediction mode: a key frame uses the first of each.
        let deltas: [i32; 8] = std::array::from_fn(|_| r.optional_signed(6));
        (intra_delta, sub_block_delta) = (deltas[0], deltas[4]);
    }
    if frame_level == 0 {
        return (simple, Default::default());
    }
    let filters = segments
        .resolve(segments.filter_levels, frame_level)
        .map(|level| {
            [0, sub_block_delta].map(|delta| {
                let level = (level + intra_delta + delta).clamp(0, 63);
                if level == 0 {
                    return FilterStrength::default();
                }
                let mut interior = level >> (i32::from(sharpness > 0) + i32::from(sharpness > 4));
                if sharpness > 0 {
                    interior = interior.min(9 - sharpness);
                }
                let interior = interior.max(1);
                FilterStrength {
                    limit: (2 * level + interior) as u8,
                    interior: interior as u8,
                    high_variance: u8::from(level >= 15) + u8::from(level >= 40),
                }
            })
        });
    (simple, filters)
}

/// Quantizer indices (§9.6), turned into dequantization factors (§14.1).
fn parse_quantizers(r: &mut BoolReader<'_>, segments: &Segments) -> [Quantizer; 4] {
    let base = i32::from(r.literal(7));
    let [luma_dc, second_dc, second_ac, chroma_dc, chroma_ac] =
        std::array::from_fn(|_| r.optional_signed(4));
    segments.resolve(segments.quantizers, base).map(|q| {
        let dc = |delta: i32, max: i32| i32::from(DC_QUANT[(q + delta).clamp(0, max) as usize]);
        let ac = |delta: i32| i32::from(AC_QUANT[(q + delta).clamp(0, 127) as usize]);
        Quantizer {
            luma: [dc(luma_dc, 127), ac(0)],
            luma_dc: [dc(second_dc, 127) * 2, (ac(second_ac) * 155 / 100).max(8)],
            chroma: [dc(chroma_dc, 117), ac(chroma_ac)],
        }
    })
}

/// Splits the data after the first partition into `count` token partitions (§9.5). Sizes that go
/// past the end are cut: reading then fails only if the missing data is needed. Like libwebp, this
/// refuses a stream cut before its last partition, even if no macroblock uses it.
fn split_partitions(data: &[u8], count: usize) -> Result<Vec<BoolReader<'_>>, Error> {
    let (sizes, mut rest) = data
        .split_at_checked(3 * (count - 1))
        .ok_or(Error::UnexpectedEof)?;
    let mut partitions = Vec::with_capacity(count);
    for size in sizes.chunks_exact(3) {
        let size = u32::from_le_bytes([size[0], size[1], size[2], 0]) as usize;
        let (partition, after) = rest.split_at(size.min(rest.len()));
        partitions.push(BoolReader::new(partition));
        rest = after;
    }
    if rest.is_empty() {
        return Err(Error::UnexpectedEof);
    }
    partitions.push(BoolReader::new(rest));
    Ok(partitions)
}
