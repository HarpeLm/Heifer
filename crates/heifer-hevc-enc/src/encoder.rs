//! Encoding of intra and inter pictures.
//!
//! The encoder reconstructs the picture with the decoder's own [`Reconstructor`], fed with the
//! same blocks the decoder will parse: prediction and reconstruction are therefore identical on
//! both sides by construction. Decisions are made by rate-distortion cost
//! (`distortion + λ · bits`), with the bits counted by the CABAC encoder itself:
//!
//! - coding quadtree: each split is tried against coding the whole block (64 to 8);
//! - luma prediction modes: a coarse search over the 35 modes by SATD, refined around the best,
//!   then the best few coded for real (five per block, 4×4 blocks included);
//! - chroma mode: the two best by SATD coded for real;
//! - transform tree: split up to twice; 4×4 blocks may skip the transform;
//! - levels: RDOQ (including coding nothing), sign data hiding; then SAO on the deblocked picture.
//!
//! In a P picture, a coding unit is also tried as inter: skipped or merge-predicted with a
//! residual, with a searched motion vector (AMVP), or as a partition (2N×N, N×2N or an
//! asymmetric pair, AMP) that follows two motions with one set of headers.
//!
//! Lossless pictures bypass the transform and quantization: prediction still applies, but the
//! levels are the raw residual samples, and the in-loop filters are off.

use heifer_hevc_dec::contexts::{Contexts, ctx};
use heifer_hevc_dec::inter::{Motion, MotionField, MotionSource, Mv, PartMode, PuGeom, SliceRefs};
use heifer_hevc_dec::nal::NalUnit;
use heifer_hevc_dec::params::{ParameterSets, Sps};
use heifer_hevc_dec::recon::FilterState;
use heifer_hevc_dec::recon::Frame;
use heifer_hevc_dec::recon::{IntraReferences, Reconstructor};
use heifer_hevc_dec::scan::{ScanType, scan_order};
use heifer_hevc_dec::slice::SliceHeader;
use heifer_hevc_dec::syntax::{CodingUnit, PredictionUnit, SaoParams, Sink, TransformBlock};

use crate::Error;
use crate::cabac::ArithmeticEncoder;
use crate::estimate::{BinLog, LogPoint, replay};
use crate::fast::for_rows;
use crate::params::{NalType, StreamParams, emulation_prevention_bytes, nal_unit};
use crate::rdo::{
    RdoqScratch, hide_signs, last_ctx, last_level, last_prefix, rdoq, scan_positions, sig_ctx_table,
};
use crate::sao::{self, CtbSao};
use crate::transform::{chroma_qp, forward_transform, quantize_levels, satd};

/// Wavefront parallel processing for pictures of more than one row of CTUs.
const WPP: bool = true;
const LOG2_CTB: u8 = 6;

/// `MaxNumMergeCand` of P and B pictures (`five_minus_max_num_merge_cand` 0).
const MAX_MERGE_CANDIDATES: usize = 5;

/// Encoding speed/compression trade-off for intra and sequence encoders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SpeedPreset {
    /// Faster encoding: smaller motion search window, symmetric partitions, fewer mode trials.
    Fast,
    /// Balanced speed and compression efficiency (default).
    #[default]
    Medium,
    /// The widest search: more modes and sizes of blocks and, in sequences, a wider motion search
    /// window and full partition trials.
    Slow,
    /// The fastest encoding of still pictures, all decided from the source and coded in one pass.
    /// Lossless pictures try fewer modes than with [`Fast`](Self::Fast); sequences and 4:2:2
    /// pictures are the same.
    Fastest,
    /// Between [`Medium`](Self::Medium) and [`Slow`](Self::Slow) for still pictures in 4:2:0 or
    /// grey: more sizes of blocks are tried, and chroma counts in their choice. Everything else is
    /// the same as with [`Medium`](Self::Medium).
    Thorough,
}

/// Whether any block of a transform tree has a residual.
fn tree_coded(tree: &TNode) -> bool {
    match tree {
        TNode::Leaf(luma, chroma) => luma.coded() || chroma.iter().flatten().any(Tb::coded),
        TNode::Split(blocks, _) => blocks.iter().any(tree_coded),
    }
}

/// Weighted sum of squared errors of the blocks of a transform tree.
fn tree_sse(tree: &TNode) -> f64 {
    match tree {
        TNode::Leaf(luma, chroma) => {
            luma.sse + chroma.iter().flatten().map(|tb| tb.sse).sum::<f64>()
        }
        TNode::Split(blocks, _) => blocks.iter().map(tree_sse).sum(),
    }
}

/// Approximate bits of a motion vector difference (quarter samples), for the motion search.
fn mvd_bits(mvd: [i32; 2]) -> f64 {
    mvd.iter()
        .map(|&v| {
            let a = v.unsigned_abs();
            if a == 0 {
                1.0
            } else {
                2.0 * f64::from(32 - a.leading_zeros()) + 1.0
            }
        })
        .sum()
}
/// Largest transform blocks: 32×32 (64×64 coding units split their transform).
const LOG2_MAX_TB: u8 = 5;
const LOG2_MIN_CB: u8 = 3;
/// `transform_skip_enabled_flag`: 4×4 blocks may skip the transform.
pub(crate) const TRANSFORM_SKIP: bool = true;
/// `max_transform_hierarchy_depth_intra`.
pub(crate) const MAX_TU_DEPTH: u8 = 2;

/// 8-bit planes of the picture to encode.
#[derive(Debug, Clone, Copy)]
pub struct Planes<'a> {
    /// Luma, `width × height`, row-major.
    pub y: &'a [u8],
    /// Chroma planes: `ceil(width / 2) × ceil(height / 2)` each in 4:2:0 (see
    /// [`CodingOptions::chroma_format`]), `width × height` in 4:4:4; `None` for monochrome
    /// pictures (e.g. alpha planes).
    pub chroma: Option<(&'a [u8], &'a [u8])>,
}

/// Planes of up to 10 bits per sample, for [`encode_picture16`]: same layout as [`Planes`].
#[derive(Debug, Clone, Copy)]
pub struct Planes16<'a> {
    /// Luma, `width × height`, row-major.
    pub y: &'a [u16],
    /// Chroma planes, of the same size as `y` in 4:4:4 and half its size in 4:2:0; `None` for
    /// monochrome pictures.
    pub chroma: Option<(&'a [u16], &'a [u16])>,
    /// Bits per sample: 8 (Main profile) to 10 (Main 10). Samples must fit.
    pub bit_depth: u8,
}

/// Chroma format of the planes given to [`encode_picture_with`] and [`encode_picture16_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChromaFormat {
    /// One plane, e.g. an alpha channel.
    Monochrome,
    /// 4:2:0: chroma at half width and height.
    Chroma420,
    /// 4:2:2: chroma at half width and full height, coded with the Range Extensions profile.
    Chroma422,
    /// 4:4:4: chroma at full resolution, coded with the Range Extensions profile.
    Chroma444,
}

impl ChromaFormat {
    /// `chroma_format_idc`.
    pub(crate) fn idc(self) -> u8 {
        match self {
            Self::Monochrome => 0,
            Self::Chroma420 => 1,
            Self::Chroma422 => 2,
            Self::Chroma444 => 3,
        }
    }
}

/// Coding options of one picture, for [`encode_picture_with`] and [`encode_picture16_with`].
///
/// [`encode_picture`] and [`encode_picture16`] use the format implied by their planes (4:2:0
/// with chroma, monochrome without) and lossy coding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CodingOptions {
    /// Format of the chroma planes; [`ChromaFormat::Monochrome`] requires `planes.chroma` to be
    /// `None`, the other formats require it.
    pub chroma_format: ChromaFormat,
    /// Code the picture losslessly: every coding unit bypasses the transform and quantization,
    /// and the deblocking filter and SAO are off. Decoding the picture then reproduces the input
    /// samples exactly. Only 4:4:4 can faithfully represent RGB, with `matrix_coeffs = 0`.
    pub lossless: bool,
}

impl Default for CodingOptions {
    fn default() -> Self {
        Self {
            chroma_format: ChromaFormat::Chroma420,
            lossless: false,
        }
    }
}

impl CodingOptions {
    /// Options for pictures of `chroma_format`, coded losslessly or not.
    pub const fn new(chroma_format: ChromaFormat, lossless: bool) -> Self {
        Self {
            chroma_format,
            lossless,
        }
    }
}

/// Encoding parameters.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct EncoderConfig {
    /// Quantization parameter, 0 (best quality) to 51.
    pub qp: u8,
    /// Whether samples use the full range (0..=255) rather than the video range.
    pub full_range: bool,
    /// `colour_primaries`, `transfer_characteristics` and `matrix_coeffs` (ITU-T H.273) written
    /// in the VUI.
    pub colour: (u8, u8, u8),
    /// Speed/compression preset.
    pub speed: SpeedPreset,
    /// Threads coding the rows of CTUs of a still picture in parallel (wavefront). `1` codes
    /// them on the calling thread. The output does not depend on it.
    pub threads: usize,
}

/// Threads with nothing left to do, which the pictures still being coded take over: for images made
/// of several pictures, such as the tiles of a grid (see [`encode_picture16_sharing`]).
#[derive(Debug, Default)]
pub struct SpareThreads(std::sync::Mutex<usize>);

impl SpareThreads {
    /// Lends `count` threads: the caller stops using as many.
    pub fn give(&self, count: usize) {
        *self.count() += count;
    }

    /// Takes up to `max` threads, to [`give`](Self::give) back; returns how many.
    fn take(&self, max: usize) -> usize {
        let mut count = self.count();
        let taken = max.min(*count);
        *count -= taken;
        taken
    }

    fn count(&self) -> std::sync::MutexGuard<'_, usize> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            qp: 24,
            full_range: true,
            colour: (1, 13, 6), // BT.709 primaries, sRGB transfer, BT.601 matrix
            speed: SpeedPreset::Medium,
            threads: 1,
        }
    }
}

impl EncoderConfig {
    /// Sets [`qp`](Self::qp).
    #[must_use]
    pub const fn with_qp(mut self, qp: u8) -> Self {
        self.qp = qp;
        self
    }

    /// Sets [`full_range`](Self::full_range).
    #[must_use]
    pub const fn with_full_range(mut self, full_range: bool) -> Self {
        self.full_range = full_range;
        self
    }

    /// Sets [`colour`](Self::colour).
    #[must_use]
    pub const fn with_colour(mut self, colour: (u8, u8, u8)) -> Self {
        self.colour = colour;
        self
    }

    /// Sets [`speed`](Self::speed).
    #[must_use]
    pub const fn with_speed(mut self, speed: SpeedPreset) -> Self {
        self.speed = speed;
        self
    }

    /// Sets [`threads`](Self::threads).
    #[must_use]
    pub const fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }
}

/// An encoded picture: parameter sets and slice, as NAL units without start codes.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct EncodedPicture {
    /// VPS, SPS and PPS.
    pub parameter_sets: Vec<Vec<u8>>,
    /// The slice segments of the picture (one).
    pub slices: Vec<Vec<u8>>,
    /// `general_profile_idc`.
    pub profile_idc: u8,
    /// `general_level_idc`.
    pub level_idc: u8,
    /// `chroma_format_idc`: 0, 1 or 3.
    pub chroma_format: u8,
    /// Size of the decoded picture: the input size, rounded up to even numbers in 4:2:0.
    pub width: u32,
    /// Size of the decoded picture: the input size, rounded up to even numbers in 4:2:0.
    pub height: u32,
}

impl EncodedPicture {
    /// The picture as an Annex B byte stream (start codes before each NAL unit).
    pub fn annex_b(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in self.parameter_sets.iter().chain(&self.slices) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        out
    }
}

/// Encodes one picture as an IDR frame.
pub fn encode_picture(
    width: u32,
    height: u32,
    planes: Planes<'_>,
    config: &EncoderConfig,
) -> Result<EncodedPicture, Error> {
    let wide = |p: &[u8]| p.iter().map(|&v| u16::from(v)).collect::<Vec<u16>>();
    let (y, chroma) = (
        wide(planes.y),
        planes.chroma.map(|(cb, cr)| (wide(cb), wide(cr))),
    );
    let planes = Planes16 {
        y: &y,
        chroma: chroma.as_ref().map(|(cb, cr)| (&cb[..], &cr[..])),
        bit_depth: 8,
    };
    encode_picture16(width, height, planes, config)
}

/// Encodes one picture as an IDR frame, with the chroma format and lossless mode of `options`
/// (for 4:4:4 or lossless coding; [`encode_picture`] covers 4:2:0 and monochrome).
pub fn encode_picture_with(
    width: u32,
    height: u32,
    planes: Planes<'_>,
    options: &CodingOptions,
    config: &EncoderConfig,
) -> Result<EncodedPicture, Error> {
    let wide = |p: &[u8]| p.iter().map(|&v| u16::from(v)).collect::<Vec<u16>>();
    let (y, chroma) = (
        wide(planes.y),
        planes.chroma.map(|(cb, cr)| (wide(cb), wide(cr))),
    );
    let planes = Planes16 {
        y: &y,
        chroma: chroma.as_ref().map(|(cb, cr)| (&cb[..], &cr[..])),
        bit_depth: 8,
    };
    encode_picture16_with(width, height, planes, options, config)
}

/// Encodes one picture of up to 10 bits per sample as an IDR frame (Main 10 profile above 8
/// bits). 10-bit coding avoids the banding of smooth gradients, e.g. in skies.
pub fn encode_picture16(
    width: u32,
    height: u32,
    planes: Planes16<'_>,
    config: &EncoderConfig,
) -> Result<EncodedPicture, Error> {
    let options = CodingOptions {
        chroma_format: if planes.chroma.is_some() {
            ChromaFormat::Chroma420
        } else {
            ChromaFormat::Monochrome
        },
        lossless: false,
    };
    encode_picture16_with(width, height, planes, &options, config)
}

/// Encodes one picture of up to 10 bits per sample as an IDR frame, with the chroma format and
/// lossless mode of `options`. 4:4:4 streams use the Format Range Extensions profile (4);
/// lossless streams code every coding unit with `cu_transquant_bypass_flag` and disable the
/// in-loop filters, so that decoding reproduces the samples exactly.
pub fn encode_picture16_with(
    width: u32,
    height: u32,
    planes: Planes16<'_>,
    options: &CodingOptions,
    config: &EncoderConfig,
) -> Result<EncodedPicture, Error> {
    encode_picture16_sharing(width, height, planes, options, config, None)
}

/// Like [`encode_picture16_with`], also using the threads that others give to `spare` while the
/// picture is coded. The output does not depend on them.
pub fn encode_picture16_sharing(
    width: u32,
    height: u32,
    planes: Planes16<'_>,
    options: &CodingOptions,
    config: &EncoderConfig,
    spare: Option<&SpareThreads>,
) -> Result<EncodedPicture, Error> {
    if has_fast_engine(options, config) {
        check_planes(width, height, &planes, options.chroma_format, config.qp)?;
        let half = usize::from(options.chroma_format == ChromaFormat::Chroma420);
        let (cb, cr) = planes.chroma.unwrap_or_default();
        let w = width as usize;
        let read = |first: usize, out: [&mut [u16]; 3]| {
            let chroma = (first >> half) * w.div_ceil(1 << half);
            let from = [first * w, chroma, chroma];
            for ((out, plane), from) in out.into_iter().zip([planes.y, cb, cr]).zip(from) {
                if !out.is_empty() {
                    out.copy_from_slice(&plane[from..][..out.len()]);
                }
            }
        };
        let rows = Rows16 {
            bit_depth: planes.bit_depth,
            read: &read,
        };
        return Ok(encode_fast(width, height, &rows, options, config));
    }
    encode_kind_sharing(width, height, planes, options, config, Kind::Still, spare)
        .map(|(picture, ..)| picture)
}

/// A picture that the encoder reads a few lines at a time, as it needs them. The whole of its
/// planes may then never be in memory.
#[derive(Clone, Copy)]
pub struct Rows16<'a> {
    /// Bits per sample, 8 to 10.
    pub bit_depth: u8,
    /// Called with the number of a luma line, always even, and the luma, Cb and Cr planes from
    /// that line on (from half of it for 4:2:0 chroma): fills as many whole lines as they hold.
    /// Planes that are not needed are empty. Several threads call it, for the same lines at times.
    pub read: &'a (dyn Fn(usize, [&mut [u16]; 3]) + Sync),
}

/// Like [`encode_picture16_sharing`], with the samples read as they are needed. Presets that
/// search most still hold the whole planes.
pub fn encode_rows16(
    width: u32,
    height: u32,
    rows: &Rows16<'_>,
    options: &CodingOptions,
    config: &EncoderConfig,
    spare: Option<&SpareThreads>,
) -> Result<EncodedPicture, Error> {
    check_picture(width, height, rows.bit_depth, config.qp)?;
    if has_fast_engine(options, config) {
        // The engine relies on the depth: larger samples are cut, then reported.
        let used = std::sync::atomic::AtomicU16::new(0);
        let read = |first: usize, mut out: [&mut [u16]; 3]| {
            (rows.read)(first, out.each_mut().map(|p| &mut p[..]));
            let bits = out
                .iter()
                .flat_map(|p| p.iter())
                .fold(0, |bits, &v| bits | v);
            if bits >> rows.bit_depth != 0 {
                used.fetch_or(bits, std::sync::atomic::Ordering::Relaxed);
                let max = (1 << rows.bit_depth) - 1;
                out.iter_mut()
                    .flat_map(|p| p.iter_mut())
                    .for_each(|v| *v &= max);
            }
        };
        let checked = Rows16 {
            bit_depth: rows.bit_depth,
            read: &read,
        };
        let picture = encode_fast(width, height, &checked, options, config);
        if used.into_inner() != 0 {
            return Err(Error::InvalidInput(TOO_LARGE));
        }
        return Ok(picture);
    }
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = chroma_size(w, h, options.chroma_format);
    let (mut y, mut cb, mut cr) = (vec![0; w * h], vec![0; cw * ch], vec![0; cw * ch]);
    // Starting a thread takes as long as reading ten thousand pixels.
    let per_thread = if cfg!(any(test, fuzzing)) { 1 } else { 1 << 16 };
    let threads = config.threads.min(w * h / per_thread).max(1);
    let band = h.div_ceil(threads).next_multiple_of(2);
    let chroma_band = if ch < h { band / 2 } else { band };
    if threads == 1 {
        (rows.read)(0, [&mut y, &mut cb, &mut cr]);
    } else {
        std::thread::scope(|scope| {
            let mut chroma = [&mut cb, &mut cr].map(|p| p.chunks_mut((chroma_band * cw).max(1)));
            for (i, y) in y.chunks_mut(band * w).enumerate() {
                let [cb, cr] = chroma.each_mut().map(|p| p.next().unwrap_or_default());
                scope.spawn(move || (rows.read)(i * band, [y, cb, cr]));
            }
        });
    }
    let planes = Planes16 {
        y: &y,
        chroma: (cw > 0).then_some((&cb, &cr)),
        bit_depth: rows.bit_depth,
    };
    encode_picture16_sharing(width, height, planes, options, config, spare)
}

/// Whether the fast engine codes such pictures.
fn has_fast_engine(options: &CodingOptions, config: &EncoderConfig) -> bool {
    if options.lossless {
        return matches!(
            options.chroma_format,
            ChromaFormat::Monochrome | ChromaFormat::Chroma444
        );
    }
    match config.speed {
        SpeedPreset::Fastest | SpeedPreset::Fast => {
            options.chroma_format != ChromaFormat::Chroma422
        }
        // In 4:4:4 the other engine keeps the colours better.
        SpeedPreset::Medium | SpeedPreset::Thorough | SpeedPreset::Slow => matches!(
            options.chroma_format,
            ChromaFormat::Monochrome | ChromaFormat::Chroma420
        ),
    }
}

fn encode_fast(
    width: u32,
    height: u32,
    rows: &Rows16<'_>,
    options: &CodingOptions,
    config: &EncoderConfig,
) -> EncodedPicture {
    if options.lossless {
        let mono = options.chroma_format == ChromaFormat::Monochrome;
        crate::fast::encode_lossless(width, height, rows, mono, config)
    } else {
        crate::fast::encode_lossy(width, height, rows, options, config)
    }
}

/// One picture emitted by [`SequenceEncoder::push`] / [`SequenceEncoder::flush`], in decoding
/// order.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct EncodedSequenceFrame {
    /// Encoded HEVC picture.
    pub picture: EncodedPicture,
    /// Whether the picture is an IDR sync sample.
    pub keyframe: bool,
    /// 0-based display order index across the stream fed to [`SequenceEncoder`].
    pub display_index: usize,
}

/// A frame buffered in [`SequenceEncoder`] waiting for a future anchor P frame.
struct PendingFrame {
    display_index: usize,
    y: Vec<u16>,
    chroma: Option<(Vec<u16>, Vec<u16>)>,
    bit_depth: u8,
}

impl PendingFrame {
    fn from_planes(display_index: usize, planes: Planes16<'_>) -> Self {
        Self {
            display_index,
            y: planes.y.to_vec(),
            chroma: planes.chroma.map(|(cb, cr)| (cb.to_vec(), cr.to_vec())),
            bit_depth: planes.bit_depth,
        }
    }

    fn as_planes(&self) -> Planes16<'_> {
        Planes16 {
            y: &self.y,
            chroma: self.chroma.as_ref().map(|(cb, cr)| (&cb[..], &cr[..])),
            bit_depth: self.bit_depth,
        }
    }
}

/// Encodes the pictures of an image sequence in order: an IDR picture every
/// `keyframe_interval` pictures, and P (or P and B) pictures predicted from reference pictures
/// in between (skipped blocks, merge candidates with a residual, motion vectors to a quarter
/// sample, bi-prediction, residuals, partitioned prediction blocks 2N×N, N×2N or an asymmetric
/// pair (AMP), or intra blocks, whichever costs least). Every picture of the sequence shares
/// the same parameter sets.
///
/// ```
/// use heifer_hevc_enc::encoder::{CodingOptions, EncoderConfig, Planes16, SequenceEncoder};
///
/// let (w, h) = (64u32, 48u32);
/// let mut encoder = SequenceEncoder::new(w, h, CodingOptions::default(), EncoderConfig::default(), 30);
/// for n in 0..3u16 {
///     let y = vec![100 + 10 * n; (w * h) as usize];
///     let c = vec![128u16; (w * h / 4) as usize];
///     let planes = Planes16 { y: &y, chroma: Some((&c, &c)), bit_depth: 8 };
///     let (picture, keyframe) = encoder.encode(planes).unwrap();
///     assert_eq!(keyframe, n == 0);
///     assert_eq!(picture.slices.len(), 1);
/// }
/// ```
pub struct SequenceEncoder {
    width: u32,
    height: u32,
    options: CodingOptions,
    config: EncoderConfig,
    keyframe_interval: usize,
    b_frames: usize,
    /// Display-order pictures encoded or queued so far.
    count: usize,
    /// POC of the most recently encoded anchor picture (within the current GOP).
    poc: u32,
    /// The filtered reconstruction, motion field and POC of the last anchor picture (IDR or P).
    reference: Option<(u32, Frame, MotionField)>,
    /// Frames buffered between the last anchor and the next P anchor when `b_frames > 0`.
    pending: Vec<PendingFrame>,
}

impl std::fmt::Debug for SequenceEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SequenceEncoder")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("keyframe_interval", &self.keyframe_interval)
            .field("b_frames", &self.b_frames)
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

impl SequenceEncoder {
    /// An encoder of `width`×`height` pictures, with an IDR picture every
    /// `keyframe_interval` pictures (at least 1: 1 codes every picture as an IDR picture).
    pub fn new(
        width: u32,
        height: u32,
        options: CodingOptions,
        config: EncoderConfig,
        keyframe_interval: usize,
    ) -> Self {
        Self {
            width,
            height,
            options,
            config,
            keyframe_interval: keyframe_interval.max(1),
            b_frames: 0,
            count: 0,
            poc: 0,
            reference: None,
            pending: Vec::new(),
        }
    }

    /// Sets the maximum number of consecutive B pictures coded between P/IDR anchor pictures
    /// (`0` for low-delay P-only sequences). Use [`push`](Self::push) and [`flush`](Self::flush)
    /// when `b_frames > 0`. Values of `3` or more use hierarchical referenced B pictures.
    /// At most 127: a larger POC jump between anchors exceeds half the 8-bit POC LSB range.
    #[must_use]
    pub fn with_b_frames(mut self, b_frames: usize) -> Self {
        self.b_frames = b_frames.min(127);
        self
    }

    /// Rejects a picture whose bit depth differs from its GOP's: only IDR pictures carry an SPS.
    fn check_bit_depth(&self, planes: &Planes16<'_>) -> Result<(), Error> {
        if self
            .reference
            .as_ref()
            .is_some_and(|(_, r, _)| r.bit_depth[0] != planes.bit_depth)
        {
            return Err(Error::InvalidInput("bit depth changed within a GOP"));
        }
        Ok(())
    }

    fn reorder_pics(&self) -> u8 {
        b_tree_depth(self.b_frames)
    }

    /// Encodes the next picture synchronously (for `b_frames == 0`). Returns it, and whether
    /// it is an IDR picture (a sync sample: decodable without the pictures before it).
    pub fn encode(&mut self, planes: Planes16<'_>) -> Result<(EncodedPicture, bool), Error> {
        let keyframe = self.count % self.keyframe_interval == 0;
        if !keyframe {
            self.check_bit_depth(&planes)?;
        }
        let poc = if keyframe { 0 } else { self.poc + 1 };
        let kind = match &self.reference {
            Some((ref_poc, reference, ref_motion)) if !keyframe => Kind::P {
                poc,
                ref_poc: *ref_poc as i32,
                reference,
                ref_motion: Some(ref_motion),
                reorder_pics: 0,
            },
            _ => Kind::SequenceIdr { reorder_pics: 0 },
        };
        let (picture, recon, motion, _) = encode_kind(
            self.width,
            self.height,
            planes,
            &self.options,
            &self.config,
            kind,
        )?;
        self.poc = poc;
        self.reference = Some((poc, recon, motion));
        self.count += 1;
        Ok((picture, keyframe))
    }

    /// Feeds the next picture in display order and returns zero or more pictures in decoding
    /// order. Call [`flush`](Self::flush) after the last picture of the sequence.
    pub fn push(&mut self, planes: Planes16<'_>) -> Result<Vec<EncodedSequenceFrame>, Error> {
        if self.b_frames == 0 {
            let display_index = self.count;
            let (picture, keyframe) = self.encode(planes)?;
            return Ok(vec![EncodedSequenceFrame {
                picture,
                keyframe,
                display_index,
            }]);
        }
        let keyframe = self.count % self.keyframe_interval == 0;
        let reorder_pics = self.reorder_pics();
        if keyframe {
            let mut out = self.flush()?;
            let display_index = self.count;
            let (picture, recon, motion, _) = encode_kind(
                self.width,
                self.height,
                planes,
                &self.options,
                &self.config,
                Kind::SequenceIdr { reorder_pics },
            )?;
            self.poc = 0;
            self.reference = Some((0, recon, motion));
            self.count += 1;
            out.push(EncodedSequenceFrame {
                picture,
                keyframe: true,
                display_index,
            });
            return Ok(out);
        }
        self.check_bit_depth(&planes)?;
        self.pending
            .push(PendingFrame::from_planes(self.count, planes));
        self.count += 1;
        if self.pending.len() > self.b_frames {
            self.flush()
        } else {
            Ok(Vec::new())
        }
    }

    /// Encodes any buffered frames waiting for a future anchor picture, in decoding order.
    pub fn flush(&mut self) -> Result<Vec<EncodedSequenceFrame>, Error> {
        if self.pending.is_empty() {
            return Ok(Vec::new());
        }
        let (prev_poc, prev_ref, prev_motion) = self
            .reference
            .as_ref()
            .expect("GOP starts with an IDR picture");
        let prev_poc = *prev_poc;
        let reorder_pics = self.reorder_pics();
        let anchor_offset = self.pending.len() as u32;
        let p_poc = prev_poc + anchor_offset;
        let anchor = self.pending.last().expect("non-empty pending");
        let (p_pic, p_recon, p_motion, _) = encode_kind(
            self.width,
            self.height,
            anchor.as_planes(),
            &self.options,
            &self.config,
            Kind::P {
                poc: p_poc,
                ref_poc: prev_poc as i32,
                reference: prev_ref,
                ref_motion: Some(prev_motion),
                reorder_pics,
            },
        )?;
        let mut out = Vec::with_capacity(self.pending.len());
        out.push(EncodedSequenceFrame {
            picture: p_pic,
            keyframe: false,
            display_index: anchor.display_index,
        });
        let b_slice_count = self.pending.len() - 1;
        if b_slice_count > 0 {
            self.encode_b_span(
                prev_poc,
                (prev_ref, prev_motion),
                p_poc,
                (&p_recon, &p_motion),
                &self.pending[..b_slice_count],
                &[],
                reorder_pics,
                &mut out,
            )?;
        }
        self.poc = p_poc;
        self.reference = Some((p_poc, p_recon, p_motion));
        self.pending.clear();
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_b_span(
        &self,
        left_poc: u32,
        left: (&Frame, &MotionField),
        right_poc: u32,
        right: (&Frame, &MotionField),
        inner: &[PendingFrame],
        kept_pos: &[u32],
        reorder_pics: u8,
        out: &mut Vec<EncodedSequenceFrame>,
    ) -> Result<(), Error> {
        let base_poc = left_poc + 1;
        let pos_for = |curr: u32| -> Vec<(u32, bool)> {
            let mut pos = Vec::with_capacity(1 + kept_pos.len());
            pos.push((right_poc - curr, true));
            for &kp in kept_pos {
                pos.push((kp - curr, false));
            }
            pos
        };
        if inner.len() >= 3 {
            let mid = inner.len() / 2;
            let mid_poc = base_poc + mid as u32;
            let (b_pic, b_recon, b_motion, _) = encode_kind(
                self.width,
                self.height,
                inner[mid].as_planes(),
                &self.options,
                &self.config,
                Kind::B {
                    poc: mid_poc,
                    ref_pocs: [left_poc as i32, right_poc as i32],
                    references: [left.0, right.0],
                    ref_motions: [Some(left.1), Some(right.1)],
                    pos_refs: pos_for(mid_poc),
                    reference_pic: true,
                    reorder_pics,
                },
            )?;
            out.push(EncodedSequenceFrame {
                picture: b_pic,
                keyframe: false,
                display_index: inner[mid].display_index,
            });
            let mut left_kept = Vec::with_capacity(1 + kept_pos.len());
            left_kept.push(right_poc);
            left_kept.extend_from_slice(kept_pos);
            self.encode_b_span(
                left_poc,
                left,
                mid_poc,
                (&b_recon, &b_motion),
                &inner[..mid],
                &left_kept,
                reorder_pics,
                out,
            )?;
            self.encode_b_span(
                mid_poc,
                (&b_recon, &b_motion),
                right_poc,
                right,
                &inner[mid + 1..],
                kept_pos,
                reorder_pics,
                out,
            )?;
            return Ok(());
        }
        for (j, frame) in inner.iter().enumerate() {
            let b_poc = base_poc + j as u32;
            let (b_pic, _, _, _) = encode_kind(
                self.width,
                self.height,
                frame.as_planes(),
                &self.options,
                &self.config,
                Kind::B {
                    poc: b_poc,
                    ref_pocs: [left_poc as i32, right_poc as i32],
                    references: [left.0, right.0],
                    ref_motions: [Some(left.1), Some(right.1)],
                    pos_refs: pos_for(b_poc),
                    reference_pic: false,
                    reorder_pics,
                },
            )?;
            out.push(EncodedSequenceFrame {
                picture: b_pic,
                keyframe: false,
                display_index: frame.display_index,
            });
        }
        Ok(())
    }
}

/// Depth of the dyadic B-frame hierarchy (`0` = none, `1` = 1–2 B-frames, `2` = 3–5, ...).
fn b_tree_depth(len: usize) -> u8 {
    if len == 0 {
        0
    } else if len < 3 {
        1
    } else {
        let mid = len / 2;
        1 + b_tree_depth(mid).max(b_tree_depth(len - 1 - mid))
    }
}

/// Like [`encode_picture`], also returning the encoder's reconstruction of the picture (coded
/// size, before the in-loop filters) and how many coding units of each [`CuKind`] it chose.
#[cfg(test)]
fn encode_with_reconstruction(
    width: u32,
    height: u32,
    planes: Planes16<'_>,
    options: &CodingOptions,
    config: &EncoderConfig,
) -> Result<(EncodedPicture, Frame, [usize; 4]), Error> {
    let (pic, recon, _, kinds) = encode_kind(width, height, planes, options, config, Kind::Still)?;
    Ok((pic, recon, kinds))
}

/// What to encode: a still image, or a picture of an image sequence.
#[derive(Debug)]
pub(crate) enum Kind<'r> {
    /// A still image: an IDR picture, in a stream without reference pictures.
    Still,
    /// The first picture of a group of an image sequence: an IDR picture, in a stream whose
    /// SPS keeps reference pictures.
    SequenceIdr { reorder_pics: u8 },
    /// A P picture of POC `poc`, predicted from `reference` (`ref_poc`).
    P {
        poc: u32,
        ref_poc: i32,
        reference: &'r Frame,
        ref_motion: Option<&'r MotionField>,
        reorder_pics: u8,
    },
    /// A B picture of POC `poc`, predicted from `[past, future]`, coded as `TrailR` when
    /// `reference_pic` (hierarchical midpoint) or `TrailN` otherwise.
    B {
        poc: u32,
        ref_pocs: [i32; 2],
        references: [&'r Frame; 2],
        ref_motions: [Option<&'r MotionField>; 2],
        pos_refs: Vec<(u32, bool)>,
        reference_pic: bool,
        reorder_pics: u8,
    },
}

fn slice_qp_for(base_qp: u8, kind: &Kind<'_>, lossless: bool) -> u8 {
    if lossless {
        return base_qp;
    }
    match kind {
        Kind::Still | Kind::SequenceIdr { .. } => base_qp,
        Kind::P { .. } => base_qp.saturating_add(1).min(51),
        Kind::B {
            reference_pic: true,
            ..
        } => base_qp.saturating_add(2).min(51),
        Kind::B {
            reference_pic: false,
            ..
        } => base_qp.saturating_add(3).min(51),
    }
}

/// Adaptive quantization: the QP of each quantization group, lower where errors show. SSIM divides
/// the errors of an 8×8 window by twice its variance plus a constant (58.5 for 8 bits), so the
/// ideal λ of a block follows that sum, which is 3 QP steps per doubling. Less than half of that
/// keeps most of the gain in SSIM and costs little PSNR. Within a group, which has one QP, the
/// 8×8 blocks get weights for their distortion, by the same rule but weaker. Returns the QPs and
/// the weights, both in raster order.
fn aq_qps_grid(
    luma: &[u16],
    (w, h): (usize, usize),
    bit_depth: u8,
    slice_qp: i32,
    qg_size: usize,
    (qgs_x, qgs_y): (usize, usize),
    strength: f64,
) -> (Vec<i32>, Vec<f32>) {
    let n_qgs = qgs_x * qgs_y;
    let shift = bit_depth.saturating_sub(8);
    let blocks = qg_size / 8; // per side of a group
    let mut weights = vec![0.0f32; n_qgs * blocks * blocks];
    let mut energies = vec![0.0f64; n_qgs];
    let mut total_energy = 0.0f64;
    let mut active = 0usize;
    for qy in 0..qgs_y {
        for qx in 0..qgs_x {
            let x0 = qx * qg_size;
            let y0 = qy * qg_size;
            let x1 = (x0 + qg_size).min(w);
            let y1 = (y0 + qg_size).min(h);
            let mut qg_sum = 0.0f64;
            let mut sub_count = 0usize;
            for sy in (y0..y1).step_by(8) {
                let sy1 = (sy + 8).min(y1);
                for sx in (x0..x1).step_by(8) {
                    let sx1 = (sx + 8).min(x1);
                    let mut sum = 0u64;
                    let mut sum_sq = 0u64;
                    let mut n = 0u64;
                    for y in sy..sy1 {
                        let row = &luma[y * w + sx..y * w + sx1];
                        for &px in row {
                            let v = u64::from(px >> shift);
                            sum += v;
                            sum_sq += v * v;
                            n += 1;
                        }
                    }
                    if n > 0 {
                        let var = ((sum_sq * n - sum * sum) as f64) / ((n * n) as f64);
                        let energy = (2.0 * var + 58.5).log2();
                        weights[sy / 8 * qgs_x * blocks + sx / 8] = energy as f32;
                        qg_sum += energy;
                        sub_count += 1;
                    }
                }
            }
            if sub_count > 0 {
                let e = qg_sum / (sub_count as f64);
                for by in 0..blocks {
                    let start = (qy * blocks + by) * qgs_x * blocks + qx * blocks;
                    for weight in &mut weights[start..start + blocks] {
                        // Blocks outside the picture have none.
                        *weight = if *weight > 0.0 {
                            (0.15 * (e as f32 - *weight)).exp2()
                        } else {
                            1.0
                        };
                    }
                }
                energies[qy * qgs_x + qx] = e;
                total_energy += e;
                active += 1;
            }
        }
    }
    let avg = if active > 0 {
        total_energy / (active as f64)
    } else {
        0.0
    };
    let qps = energies
        .into_iter()
        .map(|e| {
            let delta = (strength * (e - avg)).round() as i32;
            (slice_qp + delta.clamp(-8, 8)).clamp(0, 51)
        })
        .collect();
    (qps, weights)
}

/// The chroma QP offset of a picture. The table of §8.6.1 lowers the chroma QP in 4:2:0 only;
/// 4:4:4 codes four times as many chroma samples, more coarsely where luma holds most of the
/// detail. Where chroma holds as much (coloured noise, saturated graphics), it is coded finely.
pub(crate) fn chroma_qp_offset(
    [y, cb, cr]: &[Detail; 3],
    bit_depth: u8,
    options: &CodingOptions,
) -> i32 {
    if options.chroma_format != ChromaFormat::Chroma444 || options.lossless {
        return 0;
    }
    if cb.mean(bit_depth) + cr.mean(bit_depth) < 0.8 * y.mean(bit_depth) {
        3
    } else {
        -1
    }
}

/// The variance of the whole 8×8 blocks of a plane.
#[derive(Clone, Copy, Default)]
pub(crate) struct Detail {
    sum: u64,
    blocks: u64,
}

impl Detail {
    /// Of lines of `stride` samples, the first `w` of which count.
    pub(crate) fn of(plane: &[u16], stride: usize, w: usize) -> Self {
        let mut detail = Self::default();
        for rows in plane.chunks_exact(8 * stride) {
            for x in (0..w / 8 * 8).step_by(8) {
                let (mut s, mut sq) = (0u64, 0u64);
                for &v in (0..8).flat_map(|y| &rows[y * stride + x..][..8]) {
                    s += u64::from(v);
                    sq += u64::from(v) * u64::from(v);
                }
                detail.sum += 64 * sq - s * s;
                detail.blocks += 1;
            }
        }
        detail
    }

    pub(crate) fn add(&mut self, other: &Self) {
        self.sum += other.sum;
        self.blocks += other.blocks;
    }

    /// The mean, in 8-bit units.
    pub(crate) fn mean(&self, bit_depth: u8) -> f64 {
        let scale = 4f64.powi(i32::from(bit_depth - 8));
        self.sum as f64 / (4096 * self.blocks.max(1)) as f64 / scale
    }
}

const TOO_LARGE: &str = "sample larger than the bit depth allows";

/// Checks the size, depth and QP of a picture.
fn check_picture(width: u32, height: u32, bit_depth: u8, qp: u8) -> Result<(), Error> {
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return Err(Error::InvalidInput(
            "picture size must be 1 to 16384 pixels",
        ));
    }
    if qp > 51 {
        return Err(Error::InvalidInput("QP must be 0 to 51"));
    }
    if !(8..=10).contains(&bit_depth) {
        return Err(Error::InvalidInput("bit depth must be 8 to 10"));
    }
    Ok(())
}

/// The width and height of the chroma planes.
fn chroma_size(w: usize, h: usize, format: ChromaFormat) -> (usize, usize) {
    match format {
        ChromaFormat::Monochrome => (0, 0),
        ChromaFormat::Chroma420 => (w.div_ceil(2), h.div_ceil(2)),
        ChromaFormat::Chroma422 => (w.div_ceil(2), h),
        ChromaFormat::Chroma444 => (w, h),
    }
}

/// Checks the picture given to the encoder.
fn check_planes(
    width: u32,
    height: u32,
    planes: &Planes16<'_>,
    format: ChromaFormat,
    qp: u8,
) -> Result<(), Error> {
    check_picture(width, height, planes.bit_depth, qp)?;
    let chroma = planes.chroma.map_or([&[][..]; 2], |(cb, cr)| [cb, cr]);
    let used = |plane: &[u16]| plane.iter().fold(0, |bits, &v| bits | v);
    if (used(planes.y) | used(chroma[0]) | used(chroma[1])) >> planes.bit_depth != 0 {
        return Err(Error::InvalidInput(TOO_LARGE));
    }
    let (w, h) = (width as usize, height as usize);
    if planes.y.len() != w * h {
        return Err(Error::InvalidInput(
            "luma plane size does not match the picture",
        ));
    }
    let (cw, ch) = chroma_size(w, h, format);
    match (planes.chroma, format) {
        (
            Some((cb, cr)),
            ChromaFormat::Chroma420 | ChromaFormat::Chroma422 | ChromaFormat::Chroma444,
        ) => {
            if cb.len() != cw * ch || cr.len() != cw * ch {
                return Err(Error::InvalidInput(
                    "chroma plane size does not match the picture",
                ));
            }
        }
        (None, ChromaFormat::Monochrome) => {}
        (Some(_), ChromaFormat::Monochrome) => {
            return Err(Error::InvalidInput(
                "monochrome pictures have no chroma planes",
            ));
        }
        (None, _) => {
            return Err(Error::InvalidInput(
                "chroma planes are missing from the picture",
            ));
        }
    }
    Ok(())
}

/// Encodes a picture of the given [`Kind`]. Returns the encoded picture, the reconstruction
/// (before the in-loop filters for a still image; filtered, as decoders keep it for reference,
/// for a picture of a sequence), its motion field and how many coding units of each [`CuKind`]
/// were chosen.
pub(crate) fn encode_kind(
    width: u32,
    height: u32,
    planes: Planes16<'_>,
    options: &CodingOptions,
    config: &EncoderConfig,
    kind: Kind<'_>,
) -> Result<(EncodedPicture, Frame, MotionField, [usize; 4]), Error> {
    encode_kind_sharing(width, height, planes, options, config, kind, None)
}

/// [`encode_kind`], with the threads given to `spare` for a still picture.
fn encode_kind_sharing(
    width: u32,
    height: u32,
    planes: Planes16<'_>,
    options: &CodingOptions,
    config: &EncoderConfig,
    kind: Kind<'_>,
    spare: Option<&SpareThreads>,
) -> Result<(EncodedPicture, Frame, MotionField, [usize; 4]), Error> {
    check_planes(width, height, &planes, options.chroma_format, config.qp)?;
    let (w, h) = (width as usize, height as usize);
    let format = options.chroma_format;

    // Conformance windows crop by whole chroma samples: 2 luma samples horizontally in 4:2:0
    // and 4:2:2, vertically in 4:2:0. Odd sizes there are rounded up (HEIF crops the rest with a
    // `clap` property).
    let unit_x = match format {
        ChromaFormat::Chroma420 | ChromaFormat::Chroma422 => 2,
        _ => 1,
    };
    let unit_y = if format == ChromaFormat::Chroma420 {
        2
    } else {
        1
    };
    let reorder_pics = match kind {
        Kind::Still => 0,
        Kind::SequenceIdr { reorder_pics }
        | Kind::P { reorder_pics, .. }
        | Kind::B { reorder_pics, .. } => reorder_pics,
    };
    let slice_qp = slice_qp_for(config.qp, &kind, options.lossless);
    let qp_delta = i32::from(slice_qp) - i32::from(config.qp);
    let params = StreamParams {
        width: width.next_multiple_of(8),
        height: height.next_multiple_of(8),
        output_width: width.next_multiple_of(unit_x),
        output_height: height.next_multiple_of(unit_y),
        chroma_format: format.idc(),
        bit_depth: planes.bit_depth,
        qp: i32::from(config.qp),
        full_range: config.full_range,
        colour: config.colour,
        lossless: options.lossless,
        inter: !matches!(kind, Kind::Still),
        reorder_pics,
        // Only still pictures: the pictures of a sequence share one PPS.
        wpp: WPP
            && matches!(kind, Kind::Still)
            && height.next_multiple_of(8).div_ceil(1 << LOG2_CTB) > 1,
        tc_offset: 0,
        chroma_qp_offset: if matches!(kind, Kind::Still) {
            let details = match planes.chroma {
                Some((cb, cr)) if options.chroma_format == ChromaFormat::Chroma444 => {
                    [planes.y, cb, cr].map(|p| Detail::of(p, w, w))
                }
                _ => [Detail::default(); 3],
            };
            chroma_qp_offset(&details, planes.bit_depth, options)
        } else {
            0 // the pictures of a sequence share one PPS
        },
        log2_ctb: LOG2_CTB,
        tu_depth: MAX_TU_DEPTH,
        range_tools: Default::default(),
        sao: !options.lossless,
        transform_skip: TRANSFORM_SKIP && !options.lossless,
        qp_delta_depth: crate::params::DIFF_CU_QP_DELTA_DEPTH,
    };
    let parameter_sets = vec![params.vps(), params.sps(), params.pps()];

    // Parse what was written with the decoder: the reconstruction uses its structures.
    let mut sets = ParameterSets::default();
    for nal in &parameter_sets {
        sets.add(&NalUnit::parse(nal)?)?;
    }
    let make_header = |entry_points: &[u32]| match &kind {
        Kind::P {
            poc,
            ref_poc,
            ref_motion,
            ..
        } => {
            let delta = (i64::from(*poc) - i64::from(*ref_poc)) as u32;
            (
                params.p_slice_header(*poc, delta, ref_motion.is_some(), qp_delta),
                NalType::TrailR,
            )
        }
        Kind::B {
            poc,
            ref_pocs: [p0, _],
            ref_motions,
            pos_refs,
            reference_pic,
            ..
        } => {
            let d0 = (i64::from(*poc) - i64::from(*p0)) as u32;
            let nal = if *reference_pic {
                NalType::TrailR
            } else {
                NalType::TrailN
            };
            (
                params.b_slice_header(
                    *poc,
                    &[(d0, true)],
                    pos_refs,
                    ref_motions[1].is_some(),
                    false,
                    qp_delta,
                ),
                nal,
            )
        }
        Kind::Still | Kind::SequenceIdr { .. } => {
            (params.slice_header(entry_points), NalType::IdrWRadl)
        }
    };
    // The substream sizes are known once written: the header parsed here has placeholders.
    let ctb_rows = params.height.div_ceil(1 << LOG2_CTB) as usize;
    let placeholders = vec![1; if params.wpp { ctb_rows - 1 } else { 0 }];
    let (header_rbsp, nal_type) = make_header(&placeholders);
    let header_nal = nal_unit(nal_type, &header_rbsp);
    let header = SliceHeader::parse(
        &header_rbsp,
        &NalUnit::parse(&header_nal)?.header,
        &sets,
        None,
    )?;
    let (pps, sps) = sets.get(0)?;

    let src = Encoder::source(&params, (w, h), planes);
    let mut enc = Encoder::new(sps, pps, &params, src, planes, &header, config.speed);
    match kind {
        Kind::P {
            poc,
            ref_poc,
            reference,
            ref_motion,
            ..
        } => {
            if (reference.widths[0], reference.heights[0]) != (params.width, params.height) {
                return Err(Error::InvalidInput("reference picture of another size"));
            }
            enc.recon.set_references(
                [vec![(reference, ref_poc, false)], Vec::new()],
                [None, None],
            );
            enc.references = [Some(reference), None];
            enc.ref_motions = [ref_motion, None];
            enc.poc = poc as i32;
            enc.ref_pocs = [vec![ref_poc], Vec::new()];
            enc.ref_long_term = [vec![false], Vec::new()];
        }
        Kind::B {
            poc,
            ref_pocs: [p0, p1],
            references: [r0, r1],
            ref_motions,
            ..
        } => {
            for r in [r0, r1] {
                if (r.widths[0], r.heights[0]) != (params.width, params.height) {
                    return Err(Error::InvalidInput("reference picture of another size"));
                }
            }
            enc.recon
                .set_references([vec![(r0, p0, false)], vec![(r1, p1, false)]], [None, None]);
            enc.references = [Some(r0), Some(r1)];
            enc.ref_motions = ref_motions;
            enc.poc = poc as i32;
            enc.ref_pocs = [vec![p0], vec![p1]];
            enc.ref_long_term = [vec![false], vec![false]];
        }
        Kind::Still | Kind::SequenceIdr { .. } => {}
    }
    let (pw, ph) = (params.width, params.height);
    let ctb = 1u32 << LOG2_CTB;
    let (ctbs_x, ctbs_y) = (pw.div_ceil(ctb), ph.div_ceil(ctb));
    // Decide each 64×64 CTU with estimated rates, keeping the bins of its chosen coding.
    let log2_min_qg = LOG2_CTB - crate::params::DIFF_CU_QP_DELTA_DEPTH;
    let qg_size = 1usize << log2_min_qg;
    let qgs_x = (pw as usize).div_ceil(qg_size);
    let qgs_y = (ph as usize).div_ceil(qg_size);
    if !options.lossless && ctbs_x * ctbs_y > 1 {
        let fast = enc.speed == SpeedPreset::Fast;
        // The weights do part of the work of the QPs.
        let strength = if fast { 1.4 } else { 1.3 };
        let (qps, weights) = aq_qps_grid(
            planes.y,
            (w, h),
            planes.bit_depth,
            enc.slice_qp,
            qg_size,
            (qgs_x, qgs_y),
            strength,
        );
        enc.aq_qps = Some((qps, qgs_x));
        if matches!(kind, Kind::Still) && !fast {
            enc.weights = Some((weights.into(), qgs_x * qg_size / 8));
        }
    }
    let mut blocks = Vec::with_capacity((ctbs_x * ctbs_y) as usize);
    let initial_ctx = enc.ctx;
    let mut synced_ctx = None;
    if params.wpp && (config.threads > 1 || spare.is_some()) {
        let src = &enc.src;
        let worker = || {
            let src = std::sync::Arc::clone(src);
            let mut w = Encoder::new(sps, pps, &params, src, planes, &header, config.speed);
            w.aq_qps.clone_from(&enc.aq_qps);
            w.weights.clone_from(&enc.weights);
            w
        };
        let (ctus, bins, kinds) =
            wavefront(worker, initial_ctx, (ctbs_x, ctbs_y), config.threads, spare)?;
        for (i, ctu) in ctus.iter().enumerate() {
            let (cx, cy) = (i as u32 % ctbs_x, i as u32 / ctbs_x);
            enc.import_ctu(cx * ctb, cy * ctb, ctu);
        }
        for (total, n) in enc.kinds.iter_mut().zip(kinds) {
            *total += n;
        }
        blocks = bins;
    }
    let rows = if blocks.is_empty() { ctbs_y } else { 0 };
    for cy in 0..rows {
        for cx in 0..ctbs_x {
            if params.wpp && cx == 0 && cy > 0 {
                // A row starts with the contexts of the second CTU above, and the slice QP. The
                // transform skip statistics follow the contexts, so that rows can be coded in
                // parallel with the same result.
                (enc.ctx, enc.ts_trials) = synced_ctx.take().unwrap_or((initial_ctx, (0, 0)));
                enc.last_qp_y = enc.slice_qp;
            }
            enc.cu_qp_delta_coded = false;
            enc.quadtree(cx * ctb, cy * ctb, LOG2_CTB, 0);
            blocks.push(enc.log.take());
            if params.wpp && cx == 1 {
                synced_ctx = Some((enc.ctx, enc.ts_trials));
            }
        }
    }
    if let Some(e) = enc.recon.error.take() {
        return Err(e.into());
    }

    let borrowed = spare.map_or(0, |s| s.take(ctbs_y as usize));
    let threads = if params.wpp {
        config.threads + borrowed
    } else {
        1
    };
    enc.recon.set_threads(threads);
    // SAO is decided with the lambda of the slice QP, not of the last CTU's adaptive QP.
    enc.set_ctu_qp(enc.slice_qp);
    let enc_init_type = Contexts::init_type(header.slice_type, header.cabac_init_flag);
    // Slice data: the SAO parameters of each block, then its bins. SAO has its own contexts,
    // so the bins decided without it stay valid. Lossless streams disable SAO in the SPS.
    let bit_depth = planes.bit_depth;
    let chroma = format != ChromaFormat::Monochrome;
    // One substream per row of CTUs with WPP, else one for the slice.
    let write = |sao: &[(CtbSao, SaoParams)]| -> Vec<Vec<u8>> {
        let write_sao = |i: usize, ctx: &mut Contexts, coder: &mut ArithmeticEncoder| {
            if let Some((decision, _)) = sao.get(i) {
                let inside = (i as u32 % ctbs_x > 0, i as u32 / ctbs_x > 0);
                let mut code = |model: Option<usize>, value: u32, bits: u32| match model {
                    Some(model) => coder.encode(&mut ctx[model], value as u8),
                    None => coder.encode_bypass_bits(value, bits),
                };
                sao::write(&mut code, decision, inside, chroma, bit_depth);
            }
        };
        let initial = Contexts::new_with_type(enc.slice_qp, enc_init_type);
        let row_ctbs = if params.wpp {
            ctbs_x as usize
        } else {
            blocks.len()
        };
        let rows = blocks.len() / row_ctbs;
        // A row starts with the contexts after the second CTU of the row above: they are found
        // first, then the rows are written in parallel.
        let mut starts = vec![initial];
        while starts.len() < rows {
            let mut ctx = initial;
            if row_ctbs > 1 {
                ctx = starts[starts.len() - 1];
                let first = (starts.len() - 1) * row_ctbs;
                for (i, bins) in blocks.iter().enumerate().skip(first).take(2) {
                    write_sao(i, &mut ctx, &mut ArithmeticEncoder::new());
                    crate::estimate::replay_contexts(bins, &mut ctx);
                }
            }
            starts.push(ctx);
        }
        for_rows(rows, threads, ArithmeticEncoder::new, |row, coder| {
            let mut ctx = starts[row];
            for i in row * row_ctbs..(row + 1) * row_ctbs {
                write_sao(i, &mut ctx, coder);
                replay(&blocks[i], &mut ctx, coder);
                let last = i + 1 == blocks.len();
                coder.encode_terminate(u8::from(last)); // end_of_slice_segment_flag
            }
            if row + 1 < rows {
                coder.encode_terminate(1); // end_of_subset_one_bit, then byte_alignment()
            }
            std::mem::take(coder).finish()
        })
    };
    // SAO is chosen on the picture as the decoder reconstructs it before SAO: the deblocked
    // reconstruction (its block edges are those of the chosen codings).
    let decisions = if options.lossless {
        Vec::new()
    } else {
        let deblocked = enc.recon.deblocked();
        let src = [&enc.src[0], &enc.src[1], &enc.src[2]];
        sao::decide(
            &deblocked,
            src.map(|p| &p.samples[..]),
            src.map(|p| p.width),
            chroma,
            ctb as usize,
            bit_depth,
            enc.lambda,
            threads,
        )
    };
    let substreams = write(&decisions);
    if let Some(spare) = spare {
        spare.give(borrowed);
    }
    // Each substream ends with a one bit, and the header too: their emulation prevention bytes
    // do not depend on what precedes them.
    let sizes: Vec<u32> = substreams[..substreams.len() - 1]
        .iter()
        .map(|s| (s.len() + emulation_prevention_bytes(s)) as u32)
        .collect();
    let mut rbsp = make_header(&sizes).0;
    for substream in &substreams {
        rbsp.extend_from_slice(substream);
    }
    // The SAO parameters go to the reconstruction too, so that its filtered picture, the
    // reference of the next picture of a sequence, is the decoder's.
    for (i, (_, params)) in decisions.iter().enumerate() {
        let (cx, cy) = (i as u32 % ctbs_x, i as u32 / ctbs_x);
        enc.recon.sao(cx, cy, params);
    }

    let picture = EncodedPicture {
        parameter_sets,
        slices: vec![nal_unit(nal_type, &rbsp)],
        profile_idc: params.profile_idc(),
        level_idc: params.level_idc(),
        chroma_format: params.chroma_format,
        width: params.output_width,
        height: params.output_height,
    };
    let poc = enc.poc;
    let kinds = enc.kinds;
    let skip_filters = matches!(kind, Kind::Still);
    let (recon, motion) = enc.recon.finish_with_motion(skip_filters, poc);
    Ok((picture, recon, motion, kinds))
}

/// The ways a coding unit can be coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CuKind {
    /// One prediction block, one transform block.
    Whole,
    /// One prediction block, four transform blocks of half size.
    SplitTransform,
    /// Four 4×4 prediction and transform blocks (8×8 coding units only).
    FourBlocks,
}

/// A transform block of one component, with its levels (empty when all are zero).
#[derive(Clone)]
struct Tb {
    c: usize,
    /// Position, in samples of the component.
    x: u32,
    y: u32,
    log2_size: u8,
    mode: u8,
    levels: Vec<i32>,
    /// Whether the residual is coded without transform.
    transform_skip: bool,
    sse: f64,
}

impl Tb {
    fn coded(&self) -> bool {
        !self.levels.is_empty()
    }
}

/// Chroma blocks coded in an earlier trial of a coding unit.
struct UnitChroma {
    /// Position and `log2` of the size of the chroma block.
    block: (u32, u32, u8),
    mode: u8,
    tbs: Vec<Tb>,
    /// [`Encoder::steady_transform_skip`] before they were coded, and what they added to the
    /// transform skip statistics.
    steady: Option<bool>,
    ts_trials: (u32, u32),
}

/// How one prediction block of a partitioned coding unit is coded.
#[derive(Clone, Copy)]
enum PuCoding {
    /// Merge mode: the motion of merge candidate `idx`.
    Merge { idx: usize, motion: Motion },
    /// AMVP: explicit motion vector(s) (`L0`, `L1`, or `BI`), coded against predictors.
    Amvp {
        motion: Motion,
        flags: [bool; 2],
        mvds: [[i32; 2]; 2],
    },
}

impl PuCoding {
    /// The motion this coding predicts the block with.
    fn motion(self) -> Motion {
        match self {
            Self::Merge { motion, .. } | Self::Amvp { motion, .. } => motion,
        }
    }
}

/// A transform tree: one transform unit, or four smaller trees.
enum TNode {
    /// The luma block and, from 8×8 luma up, the chroma blocks.
    Leaf(Tb, Option<Vec<Tb>>),
    /// Four quarters and, when they are 4×4 luma blocks, the chroma blocks they share.
    Split(Vec<TNode>, Option<Vec<Tb>>),
}

impl TNode {
    fn chroma(&self) -> &Option<Vec<Tb>> {
        match self {
            Self::Leaf(_, chroma) | Self::Split(_, chroma) => chroma,
        }
    }

    /// Whether Cb (`k` = 0) or Cr (1) has residual anywhere in the tree.
    fn chroma_cbf(&self, k: usize) -> bool {
        self.chroma()
            .as_ref()
            .is_some_and(|c| c.iter().any(|tb| tb.c == k + 1 && tb.coded()))
            || matches!(self, Self::Split(blocks, _) if blocks.iter().any(|b| b.chroma_cbf(k)))
    }

    fn residual(&self) -> bool {
        self.chroma_cbf(0)
            || self.chroma_cbf(1)
            || match self {
                Self::Leaf(luma, _) => luma.coded(),
                Self::Split(blocks, _) => blocks.iter().any(Self::residual),
            }
    }

    fn sse(&self) -> f64 {
        let chroma: f64 = self.chroma().iter().flatten().map(|tb| tb.sse).sum();
        chroma
            + match self {
                Self::Leaf(luma, _) => luma.sse,
                Self::Split(blocks, _) => blocks.iter().map(Self::sse).sum(),
            }
    }
}

/// The reference samples of the block of a component at (x, y), of size n.
type BlockReferences = (Option<(u32, u32, usize)>, IntraReferences);

/// Sample, depth and mode buffers of a [`Snapshot`].
type SnapshotBuffers = ([Vec<u16>; 3], Vec<u8>, Vec<u8>, Vec<u8>);

/// A source plane, padded to the coded size by repeating the last column and row.
struct Plane {
    width: usize,
    samples: Vec<i32>,
}

impl Plane {
    fn padded(src: &[u16], w: usize, h: usize, pw: usize, ph: usize) -> Self {
        let mut samples = Vec::with_capacity(pw * ph);
        for y in 0..ph {
            let row = &src[y.min(h - 1) * w..][..w];
            samples.extend(row.iter().map(|&v| i32::from(v)));
            samples.extend(std::iter::repeat_n(i32::from(row[w - 1]), pw - w));
        }
        Self { width: pw, samples }
    }
}

/// Everything needed to go back to an earlier encoder state for one block.
struct Snapshot {
    /// Whether the block was coded when the snapshot was taken.
    coded: bool,
    cu_qp_delta_coded: bool,
    last_qp_y: i32,
    qp_pred: i32,
    qp: i32,
    log: LogPoint,
    ctx: Contexts,
    /// Reconstructed samples of the block, per component; empty if not needed.
    samples: [Vec<u16>; 3],
    depth: Vec<u8>,
    modes: Vec<u8>,
    /// Block edge flags of the deblocking filter.
    edges: Vec<u8>,
    /// In P pictures: the deblocking filter's state of the block (intra and coded flags,
    /// motion), and which of its 4×4 blocks are skipped.
    inter: Option<(FilterState, Vec<bool>, Vec<Motion>)>,
}

/// What a coded CTU leaves for the next ones: reconstructed samples, coding depth, intra mode
/// and `QpY` of each 4×4 block, and the deblocking filter's state.
struct CtuState {
    samples: [Vec<u16>; 3],
    grids: Vec<(u8, u8, i8)>,
    filter: FilterState,
}

/// What the wavefront threads share: the coded CTUs, their bins, and the rows.
struct Wavefront<'a> {
    ctus: Vec<Option<std::sync::Arc<CtuState>>>,
    bins: Vec<Option<Vec<u16>>>,
    rows: Vec<WavefrontRow<'a>>,
    /// CTUs that no thread has taken yet.
    left: usize,
    /// Encoders of the rows that are done, for the next ones.
    encoders: Vec<Box<Encoder<'a>>>,
    /// Whether a thread panicked: the others stop waiting for its CTUs.
    aborted: bool,
    error: Option<Error>,
}

/// A row of CTUs of a [`Wavefront`]. Its encoder goes from thread to thread.
struct WavefrontRow<'a> {
    encoder: Option<Box<Encoder<'a>>>,
    /// Contexts and transform skip statistics the row starts with.
    start: (Contexts, (u32, u32)),
    /// Next CTU to code, and whether a thread is coding the one before it.
    next: u32,
    busy: bool,
    /// CTUs of the row above the encoder knows of.
    imported: u32,
}

impl Wavefront<'_> {
    /// The row whose next CTU can be coded now and holds up the most: the one with the longest
    /// way to the end of the picture, where each row starts two CTUs after the one above.
    fn ready_row(&self, ctbs_x: u32) -> Option<usize> {
        let mut best = None;
        for (cy, row) in self.rows.iter().enumerate() {
            let way = i64::from(ctbs_x - row.next) - 2 * cy as i64;
            let ready = !row.busy
                && row.next < ctbs_x
                && (cy == 0 || {
                    let above = &self.rows[cy - 1];
                    above.next - u32::from(above.busy) >= (row.next + 2).min(ctbs_x)
                });
            if ready && best.is_none_or(|(b, _)| way > b) {
                best = Some((way, cy));
            }
        }
        best.map(|(_, cy)| cy)
    }
}

/// Codes the CTUs of a still picture on `threads` threads, each row with its own encoder from
/// `new_encoder`: a CTU starts once the CTU above and to its right is coded. A thread takes any CTU
/// that is ready, so that a row on a slow core does not hold up the threads below. Returns the
/// coded CTUs and their bins in raster order, as the sequential loop would make them, and the
/// counts of coding unit kinds. Threads given to `spare` meanwhile join.
#[allow(clippy::type_complexity)] // Private, used once.
fn wavefront<'a>(
    new_encoder: impl Fn() -> Encoder<'a> + Sync,
    initial_ctx: Contexts,
    (ctbs_x, ctbs_y): (u32, u32),
    threads: usize,
    spare: Option<&SpareThreads>,
) -> Result<(Vec<std::sync::Arc<CtuState>>, Vec<Vec<u16>>, [usize; 4]), Error> {
    use std::sync::{Condvar, Mutex};
    let ctb = 1u32 << LOG2_CTB;
    let count = (ctbs_x * ctbs_y) as usize;
    let shared = Mutex::new(Wavefront {
        ctus: vec![None; count],
        bins: vec![None; count],
        rows: (0..ctbs_y)
            .map(|_| WavefrontRow {
                encoder: None,
                start: (initial_ctx, (0, 0)),
                next: 0,
                busy: false,
                imported: 0,
            })
            .collect(),
        left: count,
        encoders: Vec::new(),
        aborted: false,
        error: None,
    });
    let ready = Condvar::new();
    let lock = || {
        shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    /// Wakes the other threads when its thread unwinds, so that a panic does not hang them.
    struct Abort<'s, 'e>(&'s Mutex<Wavefront<'e>>, &'s Condvar);
    impl Drop for Abort<'_, '_> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                let mut state = self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.aborted = true;
                drop(state);
                self.1.notify_all();
            }
        }
    }
    // `recruit` is called between CTUs.
    let run = |recruit: &dyn Fn()| {
        let _abort = Abort(&shared, &ready);
        let mut state = lock();
        loop {
            if state.error.is_some() || state.aborted || state.left == 0 {
                return;
            }
            let Some(row) = state.ready_row(ctbs_x) else {
                state = ready
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                continue;
            };
            // Take the CTU, and those of the row above that it sees.
            let (cx, cy) = (state.rows[row].next, row as u32);
            let needed = if cy > 0 { (cx + 2).min(ctbs_x) } else { 0 };
            let imported = std::mem::replace(&mut state.rows[row].imported, needed);
            let above: Vec<_> = (imported..needed)
                .map(|x| (x, state.ctus[((cy - 1) * ctbs_x + x) as usize].clone()))
                .collect();
            state.rows[row].next += 1;
            state.rows[row].busy = true;
            state.left -= 1;
            let start = state.rows[row].start;
            let encoder = state.rows[row].encoder.take();
            let encoder = encoder.or_else(|| state.encoders.pop());
            drop(state);

            recruit();
            let mut enc = encoder.unwrap_or_else(|| Box::new(new_encoder()));
            for (x, ctu) in above {
                if let Some(ctu) = ctu {
                    enc.import_above(x * ctb, (cy - 1) * ctb, &ctu);
                }
            }
            if cx == 0 {
                (enc.ctx, enc.ts_trials) = start;
                enc.last_qp_y = enc.slice_qp;
            }
            enc.cu_qp_delta_coded = false;
            enc.quadtree(cx * ctb, cy * ctb, LOG2_CTB, 0);
            let bins = enc.log.take();
            let ctu = std::sync::Arc::new(enc.export_ctu(cx * ctb, cy * ctb));

            state = lock();
            if let Some(e) = enc.recon.error.take() {
                state.error = Some(e.into());
            }
            let i = (cy * ctbs_x + cx) as usize;
            state.ctus[i] = Some(ctu);
            state.bins[i] = Some(bins);
            if cx == 1 && cy + 1 < ctbs_y {
                state.rows[row + 1].start = (enc.ctx, enc.ts_trials);
            }
            state.rows[row].busy = false;
            if cx + 1 < ctbs_x {
                state.rows[row].encoder = Some(enc);
            } else {
                state.encoders.push(enc);
            }
            ready.notify_all();
        }
    };
    std::thread::scope(|scope| {
        // More threads would only wait for each other: a row starts two CTUs after the one above.
        let most = (ctbs_x as usize).div_ceil(2).min(ctbs_y as usize);
        let started = std::cell::Cell::new(threads.min(most).max(1));
        for _ in 1..started.get() {
            scope.spawn(|| run(&|| {}));
        }
        run(&|| {
            let Some(spare) = spare else { return };
            for _ in 0..spare.take(most.saturating_sub(started.get())) {
                started.set(started.get() + 1);
                scope.spawn(|| {
                    run(&|| {});
                    spare.give(1);
                });
            }
        });
    });
    let state = shared
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(e) = state.error {
        return Err(e);
    }
    let ctus = state
        .ctus
        .into_iter()
        .map(|c| c.expect("every CTU is coded"))
        .collect();
    let bins = state
        .bins
        .into_iter()
        .map(|b| b.expect("every CTU is coded"))
        .collect();
    let mut kinds = [0; 4];
    for encoder in &state.encoders {
        for (total, n) in kinds.iter_mut().zip(encoder.kinds) {
            *total += n;
        }
    }
    Ok((ctus, bins, kinds))
}

struct Encoder<'a> {
    recon: Reconstructor<'a>,
    /// Whether the picture is an inter picture (P or B): coding units start with
    /// `cu_skip_flag` and `pred_mode_flag`.
    inter_slice: bool,
    /// Whether the picture is a B picture (`RefPicList1` active).
    b_slice: bool,
    /// Bins of the trials, with their estimated rates.
    log: BinLog,
    ctx: Contexts,
    src: std::sync::Arc<[Plane; 3]>,
    chroma: bool,
    /// Horizontal chroma subsampling factor: 2 in 4:2:0 and 4:2:2, 1 in 4:4:4 (and for
    /// monochrome).
    csx: usize,
    /// Vertical chroma subsampling factor: 2 in 4:2:0, 1 otherwise.
    csy: usize,
    /// Whether coding units bypass the transform and quantization.
    lossless: bool,
    width: u32,
    height: u32,
    slice_qp: i32,
    last_qp_y: i32,
    qp_pred: i32,
    cu_qp_delta_coded: bool,
    aq_qps: Option<(Vec<i32>, usize)>,
    /// Weight of the luma distortion of each 8×8 block (see [`aq_qps_grid`]), and their number
    /// per row; still pictures of Medium and Slow only.
    weights: Option<(std::sync::Arc<[f32]>, usize)>,
    cu_qp_map: Vec<i8>,
    /// `QpY`, and the quantization parameters `Qp′Y` and `Qp′C` (with `QpBdOffset`).
    qp: i32,
    qp_luma: i32,
    qp_c: i32,
    /// `pps_cb_qp_offset`; Cr has the same.
    chroma_qp_offset: i32,
    bit_depth: u8,
    lambda: f64,
    sqrt_lambda: f64,
    /// Coding tree depth and luma intra mode of each 4×4 block.
    depth: Vec<u8>,
    modes: Vec<u8>,
    /// Whether each 4×4 block belongs to a skipped coding unit (P pictures).
    skipped: Vec<bool>,
    /// Motion of each 4×4 block (P pictures), for the candidates of the following blocks.
    motion: Vec<Motion>,
    /// Skipped and other inter coding units chosen, for tests.
    skipped_cus: usize,
    inter_cus: usize,
    /// Whether the transform blocks being coded belong to an inter coding unit: DCT only,
    /// prediction taken from the picture.
    inter_block: bool,
    /// The reference pictures of a P or B picture (`L0` and optional `L1`), the POCs of the
    /// current and reference pictures, and `Log2ParMrgLevel`.
    references: [Option<&'a Frame>; 2],
    ref_motions: [Option<&'a MotionField>; 2],
    temporal_mvp: bool,
    collocated_from_l0: bool,
    speed: SpeedPreset,
    poc: i32,
    ref_pocs: [Vec<i32>; 2],
    ref_long_term: [Vec<bool>; 2],
    par_mrg_level: u8,
    grid_w: usize,
    // Scratch buffers.
    diff: Vec<i32>,
    pred: Vec<i32>,
    /// The last reference samples gathered for each component, with the position and size of
    /// their block: several modes of a block are predicted from them.
    refs: [Option<Box<BlockReferences>>; 3],
    /// The source samples of the last block predicted in each component, with its position and
    /// size.
    sources: [((u32, u32, usize), Vec<i32>); 3],
    coeffs: Vec<i32>,
    exact: Vec<f32>,
    rdoq: RdoqScratch,
    /// Best SATD cost per pixel (in units of √λ) found by the last `choose_modes`.
    last_satd: f64,
    /// Modes chosen for a block by `quadtree` before `coding_unit`, to reuse.
    mode_cache: Option<((u32, u32, u8), Vec<u8>)>,
    /// Modes and SATD of the first 32×32 block of the current 64×64 block, at its position.
    quadrant_search: Option<((u32, u32), Vec<u8>, f64)>,
    /// Whether transform blocks are coded without being reconstructed (whole-block trials).
    deferred: bool,
    /// Transform skip trials and wins.
    ts_trials: (u32, u32),
    /// Buffers of snapshots given back, reused by the next ones.
    pool: Vec<SnapshotBuffers>,
    /// Chroma mode chosen for a luma mode, in the current coding unit.
    chroma_choice: Option<u8>,
    /// Chroma blocks of the current coding unit coded as one transform unit, by chroma mode, to
    /// reuse with the other luma modes.
    unit_chroma: Vec<UnitChroma>,
    /// Coding units chosen of each kind, then transform-skipped blocks, for tests.
    kinds: [usize; 4],
    /// Rate cost of a level made significant or zero, for sign data hiding, in units of the
    /// squared quantization step.
    sdh_rate: f32,
    /// Precomputed `2^((Qp' - 4) / 3)` for luma and chroma.
    step2_luma: f64,
    step2_chroma: f64,
    /// Precomputed `lambda / weight / step2` for RDOQ (luma and chroma).
    rdoq_lambda_luma: f32,
    rdoq_lambda_chroma: f32,
}

impl<'a> Encoder<'a> {
    /// The source planes, which the encoders of a picture share.
    fn source(
        params: &StreamParams,
        (w, h): (usize, usize),
        planes: Planes16<'_>,
    ) -> std::sync::Arc<[Plane; 3]> {
        let (pw, ph) = (params.width as usize, params.height as usize);
        let csx = if matches!(params.chroma_format, 1 | 2) {
            2
        } else {
            1
        };
        let csy = if params.chroma_format == 1 { 2 } else { 1 };
        let y = Plane::padded(planes.y, w, h, pw, ph);
        let (cb, cr) = match planes.chroma {
            Some((cb, cr)) => {
                let (cw, ch) = (w.div_ceil(csx), h.div_ceil(csy));
                (
                    Plane::padded(cb, cw, ch, pw / csx, ph / csy),
                    Plane::padded(cr, cw, ch, pw / csx, ph / csy),
                )
            }
            None => (
                Plane {
                    width: 0,
                    samples: Vec::new(),
                },
                Plane {
                    width: 0,
                    samples: Vec::new(),
                },
            ),
        };
        std::sync::Arc::new([y, cb, cr])
    }

    fn new(
        sps: &'a Sps,
        pps: &'a heifer_hevc_dec::params::Pps,
        params: &StreamParams,
        src: std::sync::Arc<[Plane; 3]>,
        planes: Planes16<'_>,
        header: &SliceHeader,
        speed: SpeedPreset,
    ) -> Self {
        let (pw, ph) = (params.width as usize, params.height as usize);
        let csx = if matches!(params.chroma_format, 1 | 2) {
            2
        } else {
            1
        };
        let csy = if params.chroma_format == 1 { 2 } else { 1 };
        let mut recon = Reconstructor::new(sps, pps);
        recon.start_slice(header);
        let qp = params.qp + i32::from(header.slice_qp_delta);
        let bd_offset = 6 * i32::from(planes.bit_depth - 8);
        // For distortions measured on `bit_depth`-bit samples (4× larger per extra bit, squared).
        let lambda = LAMBDA_FACTOR
            * 2f64.powf(f64::from(qp - 12) / 3.0)
            * 4f64.powi(i32::from(planes.bit_depth - 8));
        let grid_w = pw / 4;
        // The 4:2:0 table maps QPs only for 4:2:0 (§8.6.1).
        let chroma_qp_offset = i32::from(pps.pps_cb_qp_offset);
        let qp_c = if params.chroma_format != 1 {
            (qp + chroma_qp_offset).clamp(-bd_offset, 51)
        } else {
            chroma_qp((qp + chroma_qp_offset).clamp(-bd_offset, 51))
        };
        let qp_luma = qp + bd_offset;
        let qp_c_eff = qp_c + bd_offset;
        let step2_luma = 2f64.powf(f64::from(qp_luma - 4) / 3.0);
        let step2_chroma = 2f64.powf(f64::from(qp_c_eff - 4) / 3.0);
        let chroma_w = chroma_weight(csx, chroma_qp_offset);
        Self {
            recon,
            log: BinLog::new(),
            ctx: Contexts::new_with_type(
                qp,
                Contexts::init_type(header.slice_type, header.cabac_init_flag),
            ),
            inter_slice: header.slice_type != heifer_hevc_dec::slice::SliceType::I,
            b_slice: header.slice_type == heifer_hevc_dec::slice::SliceType::B,
            src,
            chroma: planes.chroma.is_some(),
            csx,
            csy,
            lossless: params.lossless,
            width: params.width,
            height: params.height,
            slice_qp: qp,
            last_qp_y: qp,
            qp_pred: qp,
            cu_qp_delta_coded: false,
            aq_qps: None,
            weights: None,
            cu_qp_map: vec![qp as i8; grid_w * (ph / 4)],
            qp,
            qp_luma,
            qp_c: qp_c_eff,
            chroma_qp_offset,
            bit_depth: planes.bit_depth,
            lambda,
            sqrt_lambda: lambda.sqrt(),
            depth: vec![0; grid_w * (ph / 4)],
            skipped: vec![false; grid_w * (ph / 4)],
            motion: vec![Motion::NONE; grid_w * (ph / 4)],
            skipped_cus: 0,
            inter_cus: 0,
            inter_block: false,
            references: [None, None],
            ref_motions: [None, None],
            temporal_mvp: header.slice_temporal_mvp_enabled_flag,
            collocated_from_l0: header.collocated_from_l0_flag,
            // Fastest comes here only for what its own engine leaves out.
            speed: match speed {
                SpeedPreset::Fastest => SpeedPreset::Fast,
                SpeedPreset::Thorough => SpeedPreset::Medium,
                speed => speed,
            },
            poc: 0,
            ref_pocs: [Vec::new(), Vec::new()],
            ref_long_term: [Vec::new(), Vec::new()],
            par_mrg_level: pps.log2_parallel_merge_level,
            modes: vec![1; grid_w * (ph / 4)],
            grid_w,
            diff: vec![0; 32 * 32],
            pred: vec![0; 32 * 32],
            coeffs: vec![0; 32 * 32],
            exact: vec![0.0; 32 * 32],
            kinds: [0; 4],
            chroma_choice: None,
            unit_chroma: Vec::new(),
            rdoq: RdoqScratch::new(),
            last_satd: 0.0,
            mode_cache: None,
            refs: [None, None, None],
            sources: Default::default(),
            quadrant_search: None,
            pool: Vec::new(),
            ts_trials: (0, 0),
            deferred: false,
            // About 3 bits, at λ / step² (step = 2^((Qp′ - 4) / 6)).
            sdh_rate: (3.0 * lambda / step2_luma) as f32,
            step2_luma,
            step2_chroma,
            rdoq_lambda_luma: (0.75 * lambda / step2_luma) as f32,
            rdoq_lambda_chroma: (lambda / chroma_w / step2_chroma) as f32,
        }
    }

    #[inline(always)]
    fn bin(&mut self, i: usize, bin: bool) {
        self.log.encode(&mut self.ctx[i], i, u8::from(bin));
    }

    fn set_ctu_qp(&mut self, qp: i32) {
        if qp == self.qp {
            return;
        }
        let bd_offset = 6 * i32::from(self.bit_depth - 8);
        let qp_c = if self.csy == 1 {
            (qp + self.chroma_qp_offset).clamp(-bd_offset, 51)
        } else {
            chroma_qp((qp + self.chroma_qp_offset).clamp(-bd_offset, 51))
        };
        let qp_luma = qp + bd_offset;
        let qp_c_eff = qp_c + bd_offset;
        let step2_luma = 2f64.powf(f64::from(qp_luma - 4) / 3.0);
        let step2_chroma = 2f64.powf(f64::from(qp_c_eff - 4) / 3.0);
        let chroma_w = self.chroma_weight();
        let lambda = LAMBDA_FACTOR
            * 2f64.powf(f64::from(qp - 12) / 3.0)
            * 4f64.powi(i32::from(self.bit_depth - 8));
        self.qp = qp;
        self.qp_luma = qp_luma;
        self.qp_c = qp_c_eff;
        self.lambda = lambda;
        self.sqrt_lambda = lambda.sqrt();
        self.step2_luma = step2_luma;
        self.step2_chroma = step2_chroma;
        self.sdh_rate = (3.0 * lambda / step2_luma) as f32;
        self.rdoq_lambda_luma = (0.75 * lambda / step2_luma) as f32;
        self.rdoq_lambda_chroma = (lambda / chroma_w / step2_chroma) as f32;
    }

    fn maybe_write_cu_qp_delta(&mut self) {
        if self.lossless || self.cu_qp_delta_coded {
            return;
        }
        self.cu_qp_delta_coded = true;
        let delta = self.qp - self.qp_pred;
        let abs = delta.unsigned_abs();
        let prefix = abs.min(5);
        for i in 0..prefix {
            self.bin(ctx::CU_QP_DELTA_ABS + usize::from(i > 0), true);
        }
        if abs < 5 {
            self.bin(ctx::CU_QP_DELTA_ABS + usize::from(abs > 0), false);
        } else {
            self.exp_golomb_bypass(abs - 5, 0);
        }
        if abs > 0 {
            self.log.encode_bypass(u8::from(delta < 0));
        }
    }

    fn grid(&self, x: u32, y: u32) -> usize {
        (y as usize / 4) * self.grid_w + x as usize / 4
    }

    fn fill_grid(&mut self, x0: u32, y0: u32, size: u32, depth: Option<u8>, mode: Option<u8>) {
        for y in (y0..y0 + size).step_by(4) {
            for x in (x0..x0 + size).step_by(4) {
                let i = self.grid(x, y);
                if let Some(d) = depth {
                    self.depth[i] = d;
                }
                if let Some(m) = mode {
                    self.modes[i] = m;
                }
            }
        }
    }

    /// Components and their regions (in component samples: x, y, width, height) covered by a
    /// luma block.
    fn regions(
        &self,
        x0: u32,
        y0: u32,
        size: u32,
    ) -> impl Iterator<Item = (usize, u32, u32, u32, u32)> + use<> {
        let n = if self.chroma { 3 } else { 1 };
        let (sx, sy) = (self.csx as u32, self.csy as u32);
        [
            (0, x0, y0, size, size),
            (1, x0 / sx, y0 / sy, size / sx, size / sy),
            (2, x0 / sx, y0 / sy, size / sx, size / sy),
        ]
        .into_iter()
        .take(n)
    }

    /// Position of a luma sample in the chroma planes.
    fn chroma_pos(&self, x: u32, y: u32) -> (u32, u32) {
        (x / self.csx as u32, y / self.csy as u32)
    }

    /// `log2` of the size of the chroma block that covers a luma transform block.
    fn chroma_log2(&self, log2_size: u8) -> u8 {
        log2_size - self.csx.trailing_zeros() as u8
    }

    /// Largest `log2` of a chroma transform block (32×32, or 16×16 in 4:2:0).
    fn max_chroma_log2(&self) -> u8 {
        LOG2_MAX_TB - self.csx.trailing_zeros() as u8
    }

    /// Mean weight of the distortion in a luma block.
    fn luma_weight(&self, x: u32, y: u32, log2_size: u8) -> f32 {
        let Some((weights, width)) = &self.weights else {
            return 1.0;
        };
        let (x, y) = (x as usize / 8, y as usize / 8);
        let n = (1usize << log2_size).div_ceil(8);
        let rows = (y..y + n).map(|y| &weights[y * width + x..][..n]);
        rows.flatten().sum::<f32>() / (n * n) as f32
    }

    fn chroma_weight(&self) -> f64 {
        chroma_weight(self.csx, self.chroma_qp_offset)
    }

    /// Saves the state of a block, to try another coding of it and come back. Nothing reads the
    /// samples of a block not coded yet: they are not saved.
    fn snapshot(&mut self, x0: u32, y0: u32, size: u32, coded: bool, log: LogPoint) -> Snapshot {
        self.snapshot_with((x0, y0, size), coded, coded, log)
    }

    /// Like [`snapshot`](Self::snapshot), with or without the reconstructed samples. The buffers
    /// come from the ones given back with [`recycle`](Self::recycle).
    fn snapshot_with(
        &mut self,
        (x0, y0, size): (u32, u32, u32),
        coded: bool,
        with_samples: bool,
        log: LogPoint,
    ) -> Snapshot {
        let (mut samples, mut depth, mut modes, mut edges) = self.pool.pop().unwrap_or_default();
        for v in &mut samples {
            v.clear();
        }
        depth.clear();
        modes.clear();
        edges.clear();
        self.recon.save_edges(x0, y0, size, size, &mut edges);
        let regions = self.regions(x0, y0, size);
        for (c, x, y, w, h) in regions.filter(|_| with_samples) {
            let stride = self.recon.frame.widths[c] as usize;
            let plane = &self.recon.frame.planes[c];
            for row in y..y + h {
                let start = row as usize * stride + x as usize;
                samples[c].extend_from_slice(&plane[start..start + w as usize]);
            }
        }
        for y in (y0..y0 + size).step_by(4) {
            for x in (x0..x0 + size).step_by(4) {
                let i = self.grid(x, y);
                depth.push(self.depth[i]);
                modes.push(self.modes[i]);
            }
        }
        let inter = self.inter_slice.then(|| {
            let (mut skipped, mut motion) = (Vec::new(), Vec::new());
            for y in (y0..y0 + size).step_by(4) {
                for x in (x0..x0 + size).step_by(4) {
                    let i = self.grid(x, y);
                    skipped.push(self.skipped[i]);
                    motion.push(self.motion[i]);
                }
            }
            (
                self.recon.save_filter_state(x0, y0, size, size),
                skipped,
                motion,
            )
        });
        Snapshot {
            coded,
            cu_qp_delta_coded: self.cu_qp_delta_coded,
            last_qp_y: self.last_qp_y,
            qp_pred: self.qp_pred,
            qp: self.qp,
            log,
            ctx: self.ctx,
            samples,
            depth,
            modes,
            edges,
            inter,
        }
    }

    /// Gives back the buffers of a snapshot no longer needed.
    fn recycle(&mut self, s: Snapshot) {
        self.log.recycle(s.log);
        self.pool.push((s.samples, s.depth, s.modes, s.edges));
    }

    fn restore(&mut self, x0: u32, y0: u32, size: u32, s: &Snapshot) {
        self.forget_references(x0, y0, size, size);
        // Intra prediction must see the block as the decoder will: coded or not yet.
        self.recon.set_reconstructed(x0, y0, size, size, s.coded);
        self.cu_qp_delta_coded = s.cu_qp_delta_coded;
        self.last_qp_y = s.last_qp_y;
        self.qp_pred = s.qp_pred;
        self.set_ctu_qp(s.qp);
        self.log.restore(&s.log);
        self.ctx = s.ctx;
        self.recon.restore_edges(x0, y0, size, size, &s.edges);
        for (c, x, y, w, h) in self.regions(x0, y0, size) {
            let stride = self.recon.frame.widths[c] as usize;
            let plane = &mut self.recon.frame.planes[c];
            let saved = s.samples[c].chunks_exact(w as usize); // empty if not saved
            for (row, saved) in (y..y + h).zip(saved) {
                let start = row as usize * stride + x as usize;
                plane[start..start + w as usize].copy_from_slice(saved);
            }
        }
        let mut k = 0;
        for y in (y0..y0 + size).step_by(4) {
            for x in (x0..x0 + size).step_by(4) {
                let i = self.grid(x, y);
                self.depth[i] = s.depth[k];
                self.modes[i] = s.modes[k];
                if let Some((_, skipped, motion)) = &s.inter {
                    self.skipped[i] = skipped[k];
                    self.motion[i] = motion[k];
                }
                k += 1;
            }
        }
        if let Some((filter, ..)) = &s.inter {
            self.recon.restore_filter_state(x0, y0, size, size, filter);
        }
    }

    /// The state of the CTU at (`x0`, `y0`) once coded, for the other wavefront threads and for
    /// the encoder that filters the picture.
    fn export_ctu(&self, x0: u32, y0: u32) -> CtuState {
        let ctb = 1u32 << LOG2_CTB;
        let (w, h) = (ctb.min(self.width - x0), ctb.min(self.height - y0));
        let mut samples: [Vec<u16>; 3] = Default::default();
        let (sx, sy) = (self.csx as u32, self.csy as u32);
        let n = if self.chroma { 3 } else { 1 };
        for (c, v) in samples.iter_mut().enumerate().take(n) {
            let (x, y, cw, ch) = if c == 0 {
                (x0, y0, w, h)
            } else {
                (x0 / sx, y0 / sy, w / sx, h / sy)
            };
            let stride = self.recon.frame.widths[c] as usize;
            for row in y..y + ch {
                let start = row as usize * stride + x as usize;
                v.extend_from_slice(&self.recon.frame.planes[c][start..start + cw as usize]);
            }
        }
        let mut grids = Vec::new();
        for y in (y0..y0 + h).step_by(4) {
            for x in (x0..x0 + w).step_by(4) {
                let i = self.grid(x, y);
                grids.push((self.depth[i], self.modes[i], self.cu_qp_map[i]));
            }
        }
        CtuState {
            samples,
            grids,
            filter: self.recon.save_filter_state(x0, y0, w, h),
        }
    }

    /// What the row below needs of a CTU coded elsewhere: its last line of samples and of coding
    /// depths.
    fn import_above(&mut self, x0: u32, y0: u32, s: &CtuState) {
        let w = (1u32 << LOG2_CTB).min(self.width - x0);
        let y_end = y0 + (1 << LOG2_CTB);
        self.recon.set_reconstructed(x0, y_end - 4, w, 4, true);
        for (c, x, y, cw, ch) in self.regions(x0, y0, 1 << LOG2_CTB) {
            let cw = cw.min(self.recon.frame.widths[c] - x) as usize;
            let start = (y + ch - 1) as usize * self.recon.frame.widths[c] as usize + x as usize;
            let line = &s.samples[c][(ch as usize - 1) * cw..];
            self.recon.frame.planes[c][start..start + cw].copy_from_slice(line);
        }
        let below = s.grids.len() - w as usize / 4;
        let first = self.grid(x0, y_end - 4);
        for (i, &(depth, ..)) in s.grids[below..].iter().enumerate() {
            self.depth[first + i] = depth;
        }
    }

    /// Writes a CTU coded elsewhere into this encoder's picture, as if coded here.
    fn import_ctu(&mut self, x0: u32, y0: u32, s: &CtuState) {
        let ctb = 1u32 << LOG2_CTB;
        let (w, h) = (ctb.min(self.width - x0), ctb.min(self.height - y0));
        self.recon.set_reconstructed(x0, y0, w, h, true);
        self.refs = [None, None, None];
        let (sx, sy) = (self.csx as u32, self.csy as u32);
        let n = if self.chroma { 3 } else { 1 };
        for (c, v) in s.samples.iter().enumerate().take(n) {
            let (x, y, cw) = if c == 0 {
                (x0, y0, w)
            } else {
                (x0 / sx, y0 / sy, w / sx)
            };
            let stride = self.recon.frame.widths[c] as usize;
            for (row, line) in v.chunks_exact(cw as usize).enumerate() {
                let start = (y as usize + row) * stride + x as usize;
                self.recon.frame.planes[c][start..start + line.len()].copy_from_slice(line);
            }
        }
        let mut k = 0;
        for y in (y0..y0 + h).step_by(4) {
            for x in (x0..x0 + w).step_by(4) {
                let i = self.grid(x, y);
                let (depth, mode, qp) = s.grids[k];
                (self.depth[i], self.modes[i], self.cu_qp_map[i]) = (depth, mode, qp);
                k += 1;
            }
        }
        self.recon.import_filter_state(x0, y0, w, h, &s.filter);
    }

    /// `ctxInc` of `cu_skip_flag` (§9.3.4.2.2): skipped neighbours on the left and above.
    fn skip_ctx(&self, x0: u32, y0: u32) -> usize {
        usize::from(x0 > 0 && self.skipped[self.grid(x0 - 1, y0)])
            + usize::from(y0 > 0 && self.skipped[self.grid(x0, y0 - 1)])
    }

    /// The reference pictures of the current P or B picture, for motion vector prediction.
    fn slice_refs(&self) -> SliceRefs<'_> {
        let col = if self.temporal_mvp {
            self.ref_motions[usize::from(!self.collocated_from_l0)]
        } else {
            None
        };
        SliceRefs {
            poc: self.poc,
            lists: [&self.ref_pocs[0], &self.ref_pocs[1]],
            long_term: [&self.ref_long_term[0], &self.ref_long_term[1]],
            col,
            collocated_from_l0: self.collocated_from_l0,
            no_backward_pred: self.ref_pocs.iter().flatten().all(|&p| p <= self.poc),
            pic_size: (self.width, self.height),
            log2_ctb: LOG2_CTB,
        }
    }

    /// The single prediction block (2N×2N) of a coding unit.
    fn geom(x0: u32, y0: u32, size: u32) -> PuGeom {
        PuGeom {
            x_cb: x0,
            y_cb: y0,
            n_cb: size,
            x: x0,
            y: y0,
            w: size,
            h: size,
            part_idx: 0,
            part_mode: PartMode::Part2Nx2N,
        }
    }

    /// Prediction block `part_idx` of a coding unit split by `part_mode`.
    fn pu_geom(x0: u32, y0: u32, size: u32, part_mode: PartMode, part_idx: u8) -> PuGeom {
        let (x, y, w, h) = part_mode.blocks(x0, y0, size)[usize::from(part_idx)];
        PuGeom {
            x_cb: x0,
            y_cb: y0,
            n_cb: size,
            x,
            y,
            w,
            h,
            part_idx,
            part_mode,
        }
    }

    /// The distinct merge candidates of a prediction block, with their `merge_idx`.
    fn merge_candidates_of(&self, g: &PuGeom) -> Vec<(usize, Motion)> {
        let refs = self.slice_refs();
        let num_ref_idx = [1, usize::from(self.b_slice)];
        let mut out: Vec<(usize, Motion)> = Vec::new();
        for idx in 0..MAX_MERGE_CANDIDATES {
            let m = heifer_hevc_dec::inter::merge(
                self,
                &refs,
                g,
                idx,
                MAX_MERGE_CANDIDATES,
                self.par_mrg_level,
                num_ref_idx,
            );
            if !out.iter().any(|(_, o)| *o == m) {
                out.push((idx, m));
            }
        }
        out
    }

    /// Distortion of the prediction currently in the picture, over one prediction block.
    fn pu_sse(&self, g: &PuGeom) -> f64 {
        let mut d = self.block_sse_rect(0, g.x, g.y, g.w as usize, g.h as usize) as f64;
        if self.chroma {
            let (xc, yc) = self.chroma_pos(g.x, g.y);
            let (cw, ch) = (g.w as usize / self.csx, g.h as usize / self.csy);
            let mut dc = 0i64;
            for c in 1..3 {
                dc += self.block_sse_rect(c, xc, yc, cw, ch);
            }
            d += self.chroma_weight() * dc as f64;
        }
        d
    }

    /// The distinct merge candidates of a 2N×2N coding unit, with their `merge_idx`.
    fn merge_candidates(&self, x0: u32, y0: u32, size: u32) -> Vec<(usize, Motion)> {
        self.merge_candidates_of(&Self::geom(x0, y0, size))
    }

    /// Emits `inter_pred_idc` (in B slices) and each active list's `mvd_coding` + `mvp_lX_flag`.
    fn write_inter_motion(
        &mut self,
        g: &PuGeom,
        depth: u8,
        motion: Motion,
        flags: [bool; 2],
        mvds: [[i32; 2]; 2],
    ) {
        if self.b_slice {
            let uses = [motion.uses(0), motion.uses(1)];
            let bi = uses[0] && uses[1];
            if g.w + g.h != 12 {
                self.bin(ctx::INTER_PRED_IDC + usize::from(depth), bi);
            }
            if !bi {
                self.bin(ctx::INTER_PRED_IDC + 4, uses[1]);
            }
        }
        for list in 0..2 {
            if motion.uses(list) {
                self.mvd_coding(mvds[list]);
                self.bin(ctx::MVP_LX_FLAG, flags[list]);
            }
        }
    }

    /// Searches motion on `list` (0 = L0, 1 = L1) for block `g`, returning `(mv, mvp_flag, mvd)`.
    fn search_amvp(
        &self,
        list: usize,
        g: &PuGeom,
        merge_candidates: &[(usize, Motion)],
    ) -> Option<(Mv, bool, [i32; 2])> {
        self.references[list]?;
        let predictors = heifer_hevc_dec::inter::amvp(self, &self.slice_refs(), g, 0, list);
        let mut starts = vec![[0, 0], predictors[0], predictors[1]];
        for &(_, m) in merge_candidates {
            if m.uses(list) {
                starts.push(m.mv[list]);
            }
        }
        let mv = self.search_motion_rect(list, g.x, g.y, g.w, g.h, &starts, predictors[0]);
        let mvd_of = |p: Mv| {
            [
                i32::from(mv[0]) - i32::from(p[0]),
                i32::from(mv[1]) - i32::from(p[1]),
            ]
        };
        let flag = usize::from(mvd_bits(mvd_of(predictors[1])) < mvd_bits(mvd_of(predictors[0])));
        Some((mv, flag == 1, mvd_of(predictors[flag])))
    }

    /// Codes the syntax of one prediction block's merge or motion, and reconstructs it.
    fn code_pu(&mut self, g: &PuGeom, option: PuCoding) {
        self.write_pu_syntax(g, option);
        let motion = option.motion();
        self.refs = [None, None, None];
        self.recon.prediction_unit(&PredictionUnit {
            x: g.x,
            y: g.y,
            w: g.w,
            h: g.h,
            motion,
        });
        for y in (g.y..g.y + g.h).step_by(4) {
            for x in (g.x..g.x + g.w).step_by(4) {
                let i = self.grid(x, y);
                self.motion[i] = motion;
            }
        }
    }

    /// `prediction_unit()` of one block of a partitioned coding unit: `merge_flag` then either
    /// `merge_idx` or `inter_pred_idc`, motion vector difference(s) and predictor flag(s)
    /// (§7.3.8.6).
    fn write_pu_syntax(&mut self, g: &PuGeom, option: PuCoding) {
        match option {
            PuCoding::Merge { idx, .. } => {
                self.bin(ctx::MERGE_FLAG, true);
                self.merge_idx(idx);
            }
            PuCoding::Amvp {
                motion,
                flags,
                mvds,
            } => {
                self.bin(ctx::MERGE_FLAG, false);
                let depth = self.depth[self.grid(g.x_cb, g.y_cb)];
                self.write_inter_motion(g, depth, motion, flags, mvds);
            }
        }
    }

    /// The bits of a prediction block's syntax, coded and discarded.
    fn pu_syntax_bits(&mut self, g: &PuGeom, option: PuCoding) -> f64 {
        let (point, contexts) = (self.log.checkpoint(), self.ctx);
        let start = self.log.bit_count();
        self.write_pu_syntax(g, option);
        let bits = self.log.bit_count() - start;
        self.log.restore(&point);
        self.ctx = contexts;
        bits
    }

    /// Picks how to code one prediction block of a partitioned coding unit: the cheapest of its
    /// merge candidates and searched motion vector(s) (`L0`, `L1`, `BI`), by distortion and syntax
    /// bits. The block is predicted for each candidate, so its neighbours see it afterwards.
    fn choose_pu(&mut self, g: &PuGeom) -> PuCoding {
        let mut best: Option<(f64, PuCoding)> = None;
        let candidates = self.merge_candidates_of(g);
        let mut consider = |enc: &mut Self, motion: Motion, option: PuCoding| {
            enc.refs = [None, None, None];
            enc.recon.prediction_unit(&PredictionUnit {
                x: g.x,
                y: g.y,
                w: g.w,
                h: g.h,
                motion,
            });
            let j = enc.pu_sse(g) + enc.lambda * enc.pu_syntax_bits(g, option);
            if best.as_ref().is_none_or(|b| j < b.0) {
                best = Some((j, option));
            }
        };
        for &(idx, motion) in &candidates {
            consider(self, motion, PuCoding::Merge { idx, motion });
        }
        let l0 = self.search_amvp(0, g, &candidates);
        if let Some((mv0, flag0, mvd0)) = l0 {
            let m0 = Motion::l0(mv0, 0);
            consider(
                self,
                m0,
                PuCoding::Amvp {
                    motion: m0,
                    flags: [flag0, false],
                    mvds: [mvd0, [0, 0]],
                },
            );
        }
        if self.b_slice {
            let l1 = self.search_amvp(1, g, &candidates);
            if let Some((mv1, flag1, mvd1)) = l1 {
                let m1 = Motion {
                    mv: [[0, 0], mv1],
                    ref_idx: [-1, 0],
                };
                consider(
                    self,
                    m1,
                    PuCoding::Amvp {
                        motion: m1,
                        flags: [false, flag1],
                        mvds: [[0, 0], mvd1],
                    },
                );
                if let Some((mv0, flag0, mvd0)) = l0
                    && g.w + g.h != 12
                {
                    let bi = Motion {
                        mv: [mv0, mv1],
                        ref_idx: [0, 0],
                    };
                    consider(
                        self,
                        bi,
                        PuCoding::Amvp {
                            motion: bi,
                            flags: [flag0, flag1],
                            mvds: [mvd0, mvd1],
                        },
                    );
                }
            }
        }
        best.expect("a merge candidate or a motion vector was tried")
            .1
    }

    /// `part_mode` of a partitioned inter coding unit (§7.3.8.5, Table 9-43), with AMP enabled:
    /// the 2N×2N bin is not coded (a partition is already chosen), then horizontal/vertical,
    /// symmetric/asymmetric, and for an asymmetric pair a bypass bin picking the near (up or
    /// left) share or the far one. Only coded above the smallest coding unit, where the third
    /// and later bins appear, so the minimum-size binarization (N×N) is never reached.
    fn write_part_mode(&mut self, part_mode: PartMode) {
        self.bin(ctx::PART_MODE, false);
        let horizontal = matches!(
            part_mode,
            PartMode::Part2NxN | PartMode::Part2NxnU | PartMode::Part2NxnD
        );
        self.bin(ctx::PART_MODE + 1, horizontal);
        let symmetric = matches!(part_mode, PartMode::Part2NxN | PartMode::PartNx2N);
        self.bin(ctx::PART_MODE + 3, symmetric);
        if !symmetric {
            let near = matches!(part_mode, PartMode::Part2NxnU | PartMode::PartnLx2N);
            self.log.encode_bypass_bits(u32::from(!near), 1);
        }
    }

    /// Codes a partitioned inter coding unit (2N×N, N×2N or an asymmetric partition): each
    /// prediction block picks its merge candidate or motion vector, then the unit's residual is
    /// coded once. Unlike a 2N×2N merge, `rqt_root_cbf` is not inferred and is written here.
    /// Returns the distortion, or `None` when a residual was asked for and none of it is worth
    /// coding.
    fn code_partition(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        depth: u8,
        part_mode: PartMode,
        residual: bool,
    ) -> Option<f64> {
        let size = 1u32 << log2_size;
        if self.lossless {
            self.bin(ctx::CU_TRANSQUANT_BYPASS_FLAG, true);
        }
        let inc = self.skip_ctx(x0, y0);
        self.bin(ctx::CU_SKIP_FLAG + inc, false);
        self.bin(ctx::PRED_MODE_FLAG, false); // inter
        self.write_part_mode(part_mode);
        self.recon.coding_unit(&CodingUnit {
            x: x0,
            y: y0,
            log2_size,
            part_nxn: false,
            transquant_bypass: self.lossless,
            pcm: false,
            intra: false,
            qp_y: self.qp,
        });
        self.fill_grid(x0, y0, size, Some(depth), Some(1));

        // The prediction blocks, in decoding order: each one's motion is decided with the ones
        // before it already in the picture (they are its neighbours).
        let mut sse = 0.0;
        for part_idx in 0..2u8 {
            let g = Self::pu_geom(x0, y0, size, part_mode, part_idx);
            let option = self.choose_pu(&g);
            self.code_pu(&g, option);
            sse += self.pu_sse(&g);
        }

        if !residual {
            self.bin(ctx::NO_RESIDUAL_DATA_FLAG, false);
            return Some(sse);
        }
        self.inter_block = true;
        let tree = self.inter_tree(x0, y0, log2_size, true);
        self.inter_block = false;
        if !tree_coded(&tree) {
            return None;
        }
        self.bin(ctx::NO_RESIDUAL_DATA_FLAG, true);
        self.write_inter_tree(&tree, log2_size, 0, (false, false));
        Some(tree_sse(&tree))
    }

    /// Tells the reconstruction about an inter coding unit with `motion`, and records it in the
    /// grids; returns its distortion.
    fn reconstruct_inter(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        depth: u8,
        motion: Motion,
        skipped: bool,
    ) -> f64 {
        let size = 1u32 << log2_size;
        self.recon.coding_unit(&CodingUnit {
            x: x0,
            y: y0,
            log2_size,
            part_nxn: false,
            transquant_bypass: self.lossless,
            pcm: false,
            intra: false,
            qp_y: self.qp,
        });
        self.refs = [None, None, None];
        self.recon.prediction_unit(&PredictionUnit {
            x: x0,
            y: y0,
            w: size,
            h: size,
            motion,
        });
        // Not intra: neighbours take DC as its intra mode (§8.4.2).
        self.fill_grid(x0, y0, size, Some(depth), Some(1));
        for y in (y0..y0 + size).step_by(4) {
            for x in (x0..x0 + size).step_by(4) {
                let i = self.grid(x, y);
                self.skipped[i] = skipped;
                self.motion[i] = motion;
            }
        }
        let mut d = self.block_sse(0, x0, y0, size as usize) as f64;
        if self.chroma {
            let (xc, yc) = self.chroma_pos(x0, y0);
            let (cw, ch) = (size as usize / self.csx, size as usize / self.csy);
            let mut dc = 0i64;
            for c in 1..3 {
                dc += self.block_sse_rect(c, xc, yc, cw, ch);
            }
            d += self.chroma_weight() * dc as f64;
        }
        d
    }

    /// `merge_idx` of `prediction_unit()` (§7.3.8.6): truncated unary, the first bin with a
    /// context, the others bypass.
    fn merge_idx(&mut self, merge_idx: usize) {
        self.bin(ctx::MERGE_IDX, merge_idx > 0);
        if merge_idx > 0 {
            for _ in 1..merge_idx {
                self.log.encode_bypass(1);
            }
            if merge_idx < MAX_MERGE_CANDIDATES - 1 {
                self.log.encode_bypass(0);
            }
        }
    }

    /// Codes a skipped coding unit: the motion of merge candidate `merge_idx`, no residual.
    /// Returns its distortion.
    fn code_skip(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        depth: u8,
        merge_idx: usize,
        motion: Motion,
    ) -> f64 {
        if self.lossless {
            self.bin(ctx::CU_TRANSQUANT_BYPASS_FLAG, true);
        }
        let inc = self.skip_ctx(x0, y0);
        self.bin(ctx::CU_SKIP_FLAG + inc, true);
        self.merge_idx(merge_idx);
        self.reconstruct_inter(x0, y0, log2_size, depth, motion, true)
    }

    /// Codes a merge-predicted coding unit with a residual: the motion of merge candidate
    /// `merge_idx`, without the skip flag, so that the prediction error is corrected by a
    /// transform tree. `rqt_root_cbf` is inferred to be 1 for a 2N×2N merge (§7.3.8.7), so no
    /// flag is coded before the tree. Returns its distortion, or `None` when the prediction
    /// needs no residual (the skipped coding unit is then the same prediction, cheaper).
    fn code_merge(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        depth: u8,
        merge_idx: usize,
        motion: Motion,
    ) -> Option<f64> {
        if self.lossless {
            self.bin(ctx::CU_TRANSQUANT_BYPASS_FLAG, true);
        }
        let inc = self.skip_ctx(x0, y0);
        self.bin(ctx::CU_SKIP_FLAG + inc, false);
        self.bin(ctx::PRED_MODE_FLAG, false); // inter
        self.bin(ctx::PART_MODE, true); // PART_2Nx2N
        self.bin(ctx::MERGE_FLAG, true);
        self.merge_idx(merge_idx);
        self.reconstruct_inter(x0, y0, log2_size, depth, motion, false);
        self.inter_block = true;
        let tree = self.inter_tree(x0, y0, log2_size, false);
        self.inter_block = false;
        if !tree_coded(&tree) {
            return None;
        }
        self.write_inter_tree(&tree, log2_size, 0, (false, false));
        Some(tree_sse(&tree))
    }

    /// Codes an inter coding unit with `motion` (AMVP `L0`, `L1`, or `BI`, one reference
    /// picture per active list), with a residual when `residual` and the residual has any level.
    /// Returns its distortion, or `None` when a residual was asked for and none is worth coding.
    #[allow(clippy::too_many_arguments)]
    fn code_amvp(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        depth: u8,
        motion: Motion,
        flags: [bool; 2],
        mvds: [[i32; 2]; 2],
        residual: bool,
    ) -> Option<f64> {
        let size = 1u32 << log2_size;
        if self.lossless {
            self.bin(ctx::CU_TRANSQUANT_BYPASS_FLAG, true);
        }
        let inc = self.skip_ctx(x0, y0);
        self.bin(ctx::CU_SKIP_FLAG + inc, false);
        self.bin(ctx::PRED_MODE_FLAG, false); // inter
        self.bin(ctx::PART_MODE, true); // PART_2Nx2N
        self.bin(ctx::MERGE_FLAG, false);
        self.write_inter_motion(&Self::geom(x0, y0, size), depth, motion, flags, mvds);
        let d = self.reconstruct_inter(x0, y0, log2_size, depth, motion, false);
        if !residual {
            self.bin(ctx::NO_RESIDUAL_DATA_FLAG, false); // rqt_root_cbf: no residual
            return Some(d);
        }
        // The residual of the prediction just written to the picture.
        self.inter_block = true;
        let tree = self.inter_tree(x0, y0, log2_size, false);
        self.inter_block = false;
        if !tree_coded(&tree) {
            return None;
        }
        self.bin(ctx::NO_RESIDUAL_DATA_FLAG, true); // rqt_root_cbf
        self.write_inter_tree(&tree, log2_size, 0, (false, false));
        Some(tree_sse(&tree))
    }

    /// The transform tree of an inter coding unit's residual: one transform block per
    /// component (`max_transform_hierarchy_depth_inter` is 0), split above 32×32 and, when
    /// `split` (a partitioned coding unit, where `interSplitFlag` infers it), once at the root.
    /// Each block is reconstructed as it is quantized.
    fn inter_tree(&mut self, x0: u32, y0: u32, log2_size: u8, split: bool) -> TNode {
        if log2_size > LOG2_MAX_TB || (split && log2_size > 2) {
            let half = 1u32 << (log2_size - 1);
            let blocks = [(0, 0), (half, 0), (0, half), (half, half)]
                .iter()
                .map(|&(dx, dy)| self.inter_tree(x0 + dx, y0 + dy, log2_size - 1, false))
                .collect();
            return TNode::Split(blocks, None);
        }
        let luma = self.inter_tb(0, x0, y0, log2_size);
        // 4×4 luma blocks (4:2:0 / 4:2:2) share their parent's chroma blocks (see
        // `write_inter_tree`); partition splits stop above them.
        let chroma = (self.chroma && (log2_size > 2 || self.csx == 1)).then(|| {
            let (xc, yc) = self.chroma_pos(x0, y0);
            let log2_c = log2_size - u8::from(self.csx == 2);
            (1..3)
                .map(|c| self.inter_tb(c, xc, yc, log2_c))
                .collect::<Vec<_>>()
        });
        TNode::Leaf(luma, chroma)
    }

    /// Quantizes and reconstructs one transform block of an inter coding unit, whose
    /// prediction is already in the picture.
    fn inter_tb(&mut self, c: usize, x: u32, y: u32, log2_size: u8) -> Tb {
        let n = 1usize << log2_size;
        let mut pred = std::mem::take(&mut self.pred);
        let stride = self.recon.frame.widths[c] as usize;
        for row in 0..n {
            let start = (y as usize + row) * stride + x as usize;
            for (p, &v) in pred[row * n..][..n]
                .iter_mut()
                .zip(&self.recon.frame.planes[c][start..start + n])
            {
                *p = i32::from(v);
            }
        }
        self.pred = pred;
        self.diff_from_prediction(c, x, y, n);
        // Mode 1 (DC) gives the diagonal scan of inter blocks.
        let levels = if self.lossless {
            if self.diff[..n * n].iter().any(|&v| v != 0) {
                self.diff[..n * n].to_vec()
            } else {
                Vec::new()
            }
        } else {
            self.quantize(c, log2_size, 1, false, 1.0)
        };
        let sse = self.reconstruct(c, x, y, log2_size, 1, &levels, false);
        let w = if c == 0 { 1.0 } else { self.chroma_weight() };
        Tb {
            c,
            x,
            y,
            log2_size,
            mode: 1,
            levels,
            transform_skip: false,
            sse: sse as f64 * w,
        }
    }

    /// `transform_tree()` of an inter coding unit (§7.3.8.8): no `split_transform_flag`, the
    /// split above 32×32 is inferred, and the root's `cbf_luma` is inferred to be 1 without
    /// chroma residual.
    fn write_inter_tree(&mut self, tree: &TNode, log2_size: u8, depth: u8, parent: (bool, bool)) {
        let cbf = (tree.chroma_cbf(0), tree.chroma_cbf(1));
        if self.chroma && (log2_size > 2 || self.csx == 1) {
            for (coded, parent_cbf) in [(cbf.0, parent.0), (cbf.1, parent.1)] {
                if depth == 0 || parent_cbf {
                    self.bin(ctx::CBF_CHROMA + usize::from(depth), coded);
                }
            }
        }
        match tree {
            TNode::Split(blocks, _) => {
                for block in blocks {
                    self.write_inter_tree(block, log2_size - 1, depth + 1, cbf);
                }
            }
            TNode::Leaf(luma, chroma) => {
                if depth != 0 || cbf.0 || cbf.1 {
                    self.bin(ctx::CBF_LUMA + usize::from(depth == 0), luma.coded());
                }
                if luma.coded() || (log2_size == 2 && self.csx != 1 && (parent.0 || parent.1)) {
                    self.maybe_write_cu_qp_delta();
                }
                if luma.coded() {
                    self.residual_coding(luma);
                }
                for tb in chroma.iter().flatten().filter(|tb| tb.coded()) {
                    self.maybe_write_cu_qp_delta();
                    self.residual_coding(tb);
                }
            }
        }
    }

    /// `mvd_coding()` (§7.3.8.9).
    fn mvd_coding(&mut self, mvd: [i32; 2]) {
        let a = [mvd[0].unsigned_abs(), mvd[1].unsigned_abs()];
        self.bin(ctx::ABS_MVD_GREATER0_FLAG, a[0] > 0);
        self.bin(ctx::ABS_MVD_GREATER0_FLAG, a[1] > 0);
        for &v in &a {
            if v > 0 {
                // The decoder's table holds this flag's context second.
                self.bin(ctx::ABS_MVD_GREATER1_FLAG + 1, v > 1);
            }
        }
        for k in 0..2 {
            if a[k] > 0 {
                if a[k] > 1 {
                    self.exp_golomb_bypass(a[k] - 2, 1);
                }
                self.log.encode_bypass(u8::from(mvd[k] < 0));
            }
        }
    }

    /// `k`-th order Exp-Golomb code in bypass bins (§9.3.3.5).
    fn exp_golomb_bypass(&mut self, mut value: u32, mut k: u32) {
        while value >= 1 << k {
            self.log.encode_bypass(1);
            value -= 1 << k;
            k += 1;
        }
        self.log.encode_bypass(0);
        self.log.encode_bypass_bits(value, k);
    }

    /// Integer motion search of a `w`×`h` block on reference list `list` (0 = L0, 1 = L1) from
    /// the `starts` (quarter-sample vectors): the best start or vector of the window around zero
    /// motion ([`SEARCH_RANGE`]), then a diamond search with steps of 8, 4, 2 and 1 samples, then
    /// half and quarter samples. The cost is the luma SAD plus √λ times the vector difference's
    /// bits from `predictor`.
    #[allow(clippy::too_many_arguments)]
    fn search_motion_rect(
        &self,
        list: usize,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        starts: &[Mv],
        predictor: Mv,
    ) -> Mv {
        let Some(reference) = self.references[list] else {
            return [0, 0];
        };
        let plane = &reference.planes[0];
        let (stride, plane_h) = (
            i64::from(reference.widths[0]),
            i64::from(reference.heights[0]),
        );
        let src = &self.src[0];
        let (nw, nh) = (w as usize, h as usize);
        let limit = 4 * 256;
        // Early-exit integer SAD once the partial sum + MVD penalty already exceeds `best_cost`.
        let eval = |mv: Mv, best_cost: f64| -> Option<f64> {
            let mvd = [
                i32::from(mv[0]) - i32::from(predictor[0]),
                i32::from(mv[1]) - i32::from(predictor[1]),
            ];
            let mvd_cost = self.sqrt_lambda * mvd_bits(mvd);
            if mvd_cost >= best_cost {
                return None;
            }
            let sad_limit = best_cost - mvd_cost;
            let (dx, dy) = (i64::from(mv[0]) >> 2, i64::from(mv[1]) >> 2);
            let (rx, ry) = (i64::from(x0) + dx, i64::from(y0) + dy);
            let inside =
                rx >= 0 && ry >= 0 && rx + nw as i64 <= stride && ry + nh as i64 <= plane_h;
            let mut total = 0u64;
            for row in 0..nh {
                let s = &src.samples[(y0 as usize + row) * src.width + x0 as usize..][..nw];
                if inside {
                    let r = &plane[((ry + row as i64) * stride + rx) as usize..][..nw];
                    total += s
                        .iter()
                        .zip(r)
                        .map(|(&a, &b)| u64::from((a - i32::from(b)).unsigned_abs()))
                        .sum::<u64>();
                } else {
                    let yy = (ry + row as i64).clamp(0, plane_h - 1) * stride;
                    for (col, &a) in s.iter().enumerate() {
                        let xx = (rx + col as i64).clamp(0, stride - 1);
                        total +=
                            u64::from((a - i32::from(plane[(yy + xx) as usize])).unsigned_abs());
                    }
                }
                if (total as f64) >= sad_limit {
                    return None;
                }
            }
            let c = total as f64 + mvd_cost;
            (c < best_cost).then_some(c)
        };
        let integer = |mv: Mv| [mv[0] & !3, mv[1] & !3];
        let mut best = [0, 0];
        let mut best_cost = eval(best, f64::INFINITY).expect("finite initial cost");
        for &s in starts {
            let s = integer(s);
            if s == [0, 0] || s[0].unsigned_abs() > limit || s[1].unsigned_abs() > limit {
                continue;
            }
            if let Some(c) = eval(s, best_cost) {
                (best, best_cost) = (s, c);
            }
        }
        // Every integer vector of a small window around zero motion: a diamond search alone
        // gets lost in textures, whose cost has no slope to follow.
        let search_range: i16 = match self.speed {
            SpeedPreset::Fast | SpeedPreset::Fastest => 16,
            SpeedPreset::Medium | SpeedPreset::Thorough => 32,
            SpeedPreset::Slow => 48,
        };
        for dy in (-search_range..=search_range).step_by(4) {
            for dx in (-search_range..=search_range).step_by(4) {
                if dx == 0 && dy == 0 {
                    continue;
                }
                if let Some(c) = eval([dx, dy], best_cost) {
                    (best, best_cost) = ([dx, dy], c);
                }
            }
        }
        let steps: &[i16] = match self.speed {
            SpeedPreset::Slow => &[64, 32, 16, 8, 4],
            SpeedPreset::Fast
            | SpeedPreset::Fastest
            | SpeedPreset::Medium
            | SpeedPreset::Thorough => &[32, 16, 8, 4],
        };
        for &step in steps {
            loop {
                let mut moved = false;
                for (dx, dy) in [(step, 0), (-step, 0), (0, step), (0, -step)] {
                    let mv = [best[0].saturating_add(dx), best[1].saturating_add(dy)];
                    if mv[0].unsigned_abs() > limit || mv[1].unsigned_abs() > limit {
                        continue;
                    }
                    if let Some(c) = eval(mv, best_cost) {
                        (best, best_cost, moved) = (mv, c, true);
                    }
                }
                if !moved {
                    break;
                }
            }
        }
        // Half then quarter samples around the best integer vector, with the luma predicted
        // as the decoder interpolates it (8-tap filter).
        let bit_depth = self.bit_depth;
        let mut pred = vec![0i32; nw * nh];
        let mut fractional = |mv: Mv, best_cost: f64| -> Option<f64> {
            let mvd = [
                i32::from(mv[0]) - i32::from(predictor[0]),
                i32::from(mv[1]) - i32::from(predictor[1]),
            ];
            let mvd_cost = self.sqrt_lambda * mvd_bits(mvd);
            if mvd_cost >= best_cost {
                return None;
            }
            let sad_limit = best_cost - mvd_cost;
            heifer_hevc_dec::inter::predict_component(
                reference,
                0,
                x0,
                y0,
                w,
                h,
                mv,
                (1, 1),
                &mut pred,
            );
            let mut total = 0u64;
            for row in 0..nh {
                let s = &src.samples[(y0 as usize + row) * src.width + x0 as usize..][..nw];
                for (&a, &p) in s.iter().zip(&pred[row * nw..][..nw]) {
                    let v = i32::from(heifer_hevc_dec::inter::weight_uni(p, bit_depth));
                    total += u64::from((a - v).unsigned_abs());
                }
                if (total as f64) >= sad_limit {
                    return None;
                }
            }
            let c = total as f64 + mvd_cost;
            (c < best_cost).then_some(c)
        };
        let mut best_cost = fractional(best, f64::INFINITY).expect("finite initial cost");
        for step in [2i16, 1] {
            let centre = best;
            for dy in [-step, 0, step] {
                for dx in [-step, 0, step] {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let mv = [centre[0] + dx, centre[1] + dy];
                    if mv[0].unsigned_abs() > limit || mv[1].unsigned_abs() > limit {
                        continue;
                    }
                    if let Some(c) = fractional(mv, best_cost) {
                        (best, best_cost) = (mv, c);
                    }
                }
            }
        }
        best
    }

    /// Like [`block_sse`](Self::block_sse), for a `w`×`h` rectangle.
    fn block_sse_rect(&self, c: usize, x: u32, y: u32, w: usize, h: usize) -> i64 {
        let stride = self.recon.frame.widths[c] as usize;
        let rec = &self.recon.frame.planes[c];
        let src = &self.src[c];
        let mut sse = 0i64;
        for row in 0..h {
            let r = (y as usize + row) * stride + x as usize;
            let s = (y as usize + row) * src.width + x as usize;
            for col in 0..w {
                let d = i64::from(src.samples[s + col]) - i64::from(rec[r + col]);
                sse += d * d;
            }
        }
        sse
    }

    #[inline]
    fn cu_qp_at(&self, x: u32, y: u32) -> i8 {
        self.cu_qp_map[self.grid(x, y)]
    }

    #[inline]
    fn set_cu_qp_map(&mut self, x0: u32, y0: u32, size: u32, qp: i8) {
        let x_end = (x0 + size).min(self.width);
        let y_end = (y0 + size).min(self.height);
        for y in (y0..y_end).step_by(4) {
            let row = (y as usize / 4) * self.grid_w;
            for x in (x0..x_end).step_by(4) {
                self.cu_qp_map[row + x as usize / 4] = qp;
            }
        }
    }

    fn enter_qg(&mut self, x0: u32, y0: u32, log2_size: u8) {
        let log2_min_qg = LOG2_CTB - crate::params::DIFF_CU_QP_DELTA_DEPTH;
        if self.lossless || log2_size < log2_min_qg {
            return;
        }
        self.cu_qp_delta_coded = false;
        let prev = self.last_qp_y;
        let ctb_mask = !((1u32 << LOG2_CTB) - 1);
        let qp_a = if x0 > 0 && ((x0 - 1) & ctb_mask) == (x0 & ctb_mask) {
            i32::from(self.cu_qp_at(x0 - 1, y0))
        } else {
            prev
        };
        let qp_b = if y0 > 0 && ((y0 - 1) & ctb_mask) == (y0 & ctb_mask) {
            i32::from(self.cu_qp_at(x0, y0 - 1))
        } else {
            prev
        };
        self.qp_pred = (qp_a + qp_b + 1) >> 1;
        if let Some((qps, qgs_x)) = &self.aq_qps {
            let qx = (x0 as usize) >> log2_min_qg;
            let qy = (y0 as usize) >> log2_min_qg;
            let target = if log2_size == log2_min_qg {
                qps[qy * *qgs_x + qx]
            } else {
                let span = 1usize << (log2_size - log2_min_qg);
                let qgs_y = qps.len() / *qgs_x;
                let mut sum = 0i32;
                let mut cnt = 0i32;
                for dy in 0..span {
                    if qy + dy >= qgs_y {
                        break;
                    }
                    for dx in 0..span {
                        if qx + dx >= *qgs_x {
                            break;
                        }
                        sum += qps[(qy + dy) * *qgs_x + (qx + dx)];
                        cnt += 1;
                    }
                }
                if cnt > 0 {
                    (sum + cnt / 2) / cnt
                } else {
                    self.slice_qp
                }
            };
            self.set_ctu_qp(target);
        }
    }

    fn finish_leaf_qp(&mut self, x0: u32, y0: u32, size: u32) {
        let actual_qp = if self.lossless || self.cu_qp_delta_coded {
            self.qp
        } else {
            self.qp_pred
        };
        self.last_qp_y = actual_qp;
        self.set_cu_qp_map(x0, y0, size, actual_qp as i8);
        if actual_qp != self.qp {
            self.recon.set_qp_y(x0, y0, size, actual_qp);
        }
    }

    /// `coding_quadtree()`: chooses and encodes the coding tree of a block. Returns its
    /// distortion (sum of squared errors).
    fn quadtree(&mut self, x0: u32, y0: u32, log2_size: u8, depth: u8) -> f64 {
        self.enter_qg(x0, y0, log2_size);
        let size = 1u32 << log2_size;
        let half = size / 2;
        let children = [(0, 0), (half, 0), (0, half), (half, half)];
        if x0 + size > self.width || y0 + size > self.height {
            // Split inferred at the picture boundary (the coded size is a multiple of 8).
            let mut d = 0.0;
            for (dx, dy) in children {
                if x0 + dx < self.width && y0 + dy < self.height {
                    d += self.quadtree(x0 + dx, y0 + dy, log2_size - 1, depth + 1);
                }
            }
            return d;
        }
        if log2_size == LOG2_MIN_CB {
            let d = self.coding_unit(x0, y0, log2_size, depth).0;
            self.finish_leaf_qp(x0, y0, size);
            return d;
        }

        // Very detailed 32×32 blocks are split without trying them whole: the whole block
        // almost never wins there (measured), and trying it costs as much as the split. 64×64
        // blocks are tried whole only when quite flat: elsewhere, the split wins 96% of the time. 64×64
        // blocks are predicted in 32×32 transform blocks: their modes are estimated on the
        // first one.
        // Fast does the same with 16×16 blocks, and tries one mode there: that pays for its
        // optimized levels.
        let fast = self.speed == SpeedPreset::Fast;
        if log2_size >= LOG2_MAX_TB || (fast && log2_size == 4) {
            // The first 32×32 block of a 64×64 block is searched once for both.
            let modes = match self.quadrant_search.take() {
                Some((at, modes, satd)) if at == (x0, y0) && log2_size == LOG2_MAX_TB => {
                    self.last_satd = satd;
                    modes
                }
                _ => {
                    let mpm = self.mpm_candidates(x0, y0);
                    let count = if log2_size == 4 { 1 } else { 3 };
                    self.choose_modes(x0, y0, log2_size.min(LOG2_MAX_TB), mpm, count)
                }
            };
            if log2_size > LOG2_MAX_TB {
                self.quadrant_search = Some(((x0, y0), modes.clone(), self.last_satd));
            }
            self.mode_cache = Some(((x0, y0, log2_size), modes));
            let limit = if log2_size > LOG2_MAX_TB { 0.5 } else { 2.0 };
            if self.last_satd >= limit {
                self.mode_cache = None;
                self.split_cu_flag(x0, y0, depth, true);
                return children
                    .iter()
                    .map(|&(dx, dy)| self.quadtree(x0 + dx, y0 + dy, log2_size - 1, depth + 1))
                    .sum();
            }
        }
        // The whole block first, then the split if it is worth trying.
        let start_bits = self.log.bit_count();
        let outer_lambda = self.lambda;
        let start = self.snapshot(x0, y0, size, false, self.log.checkpoint());
        self.split_cu_flag(x0, y0, depth, false);
        let (d_whole, residual) = self.coding_unit(x0, y0, log2_size, depth);
        self.finish_leaf_qp(x0, y0, size);
        let j_whole = d_whole + outer_lambda * (self.log.bit_count() - start_bits);
        // Blocks that cost little per pixel are smooth enough: splitting them almost never pays.
        let per_pixel = j_whole / (outer_lambda * f64::from(size * size));
        let split_thresh = match self.speed {
            SpeedPreset::Fast | SpeedPreset::Fastest if log2_size < LOG2_MAX_TB => {
                split_threshold(log2_size) * 2.5
            }
            SpeedPreset::Fast | SpeedPreset::Fastest => split_threshold(log2_size) * 1.5,
            SpeedPreset::Medium | SpeedPreset::Thorough => split_threshold(log2_size) * 0.5,
            SpeedPreset::Slow => split_threshold(log2_size) * 0.3,
        };
        // Without residual, smaller blocks may still predict better: worth it in still pictures.
        let stop = !residual && (self.inter_slice || self.speed == SpeedPreset::Fast);
        if stop || per_pixel < split_thresh {
            self.recycle(start);
            return d_whole;
        }
        let after = self.log.checkpoint_since(&start.log);
        let whole = self.snapshot(x0, y0, size, true, after);

        self.restore(x0, y0, size, &start);
        self.recycle(start);
        self.split_cu_flag(x0, y0, depth, true);
        let mut d_split = 0.0;
        let mut j_split = 0.0;
        for &(dx, dy) in &children {
            d_split += self.quadtree(x0 + dx, y0 + dy, log2_size - 1, depth + 1);
            j_split = d_split + outer_lambda * (self.log.bit_count() - start_bits);
            // The cost only grows with the next blocks: once above the whole block, the split
            // has lost.
            if j_whole <= j_split {
                break;
            }
        }
        if j_whole <= j_split {
            self.restore(x0, y0, size, &whole);
            self.set_cu_qp_map(x0, y0, size, whole.last_qp_y as i8);
            self.recon.set_qp_y(x0, y0, size, whole.last_qp_y);
        }
        self.recycle(whole);
        if j_whole <= j_split { d_whole } else { d_split }
    }

    fn split_cu_flag(&mut self, x0: u32, y0: u32, depth: u8, split: bool) {
        let mut inc = 0;
        if x0 > 0 && self.depth[self.grid(x0 - 1, y0)] > depth {
            inc += 1;
        }
        if y0 > 0 && self.depth[self.grid(x0, y0 - 1)] > depth {
            inc += 1;
        }
        self.bin(ctx::SPLIT_CU_FLAG + inc, split);
    }

    /// Most probable modes (§8.4.2).
    fn mpm_candidates(&self, x: u32, y: u32) -> [u8; 3] {
        let a = if x > 0 {
            self.modes[self.grid(x - 1, y)]
        } else {
            1
        };
        // The above candidate must be in the same CTB row.
        let b = if y > 0 && (y - 1) >> LOG2_CTB == y >> LOG2_CTB {
            self.modes[self.grid(x, y - 1)]
        } else {
            1
        };
        if a == b {
            if a < 2 {
                [0, 1, 26]
            } else {
                [a, 2 + ((a + 29) % 32), 2 + ((a - 2 + 1) % 32)]
            }
        } else {
            let c = if a != 0 && b != 0 {
                0
            } else if a != 1 && b != 1 {
                1
            } else {
                26
            };
            [a, b, c]
        }
    }

    /// Predicts a block with the decoder's intra prediction, without writing it to the picture,
    /// and puts the difference between the source and the prediction in `self.diff`.
    fn predict(&mut self, c: usize, x: u32, y: u32, log2_size: u8, mode: u8) {
        let n = 1usize << log2_size;
        let recon = &self.recon;
        let (block, refs) = &mut **self.refs[c]
            .get_or_insert_with(|| Box::new((None, recon.intra_references(c, x, y, n))));
        if *block != Some((x, y, n)) {
            *block = Some((x, y, n));
            recon.update_references(refs, c, x, y, n);
        }
        recon.predict_from(refs, mode, &mut self.pred[..n * n]);
        self.diff_from_prediction(c, x, y, n);
    }

    /// Forgets the reference samples that a change of the picture in a luma block can alter:
    /// all but those of the blocks around it, which lie outside.
    fn forget_references(&mut self, x: u32, y: u32, w: u32, h: u32) {
        let (csx, csy) = (self.csx as u32, self.csy as u32);
        for (c, slot) in self.refs.iter_mut().enumerate() {
            let (sx, sy) = if c == 0 { (1, 1) } else { (csx, csy) };
            let Some((block, _)) = slot.as_deref_mut() else {
                continue;
            };
            let around = |(bx, by, n): (u32, u32, usize)| {
                let (bx, by, n) = (bx * sx, by * sy, n as u32);
                bx <= x && by <= y && x + w <= bx + n * sx && y + h <= by + n * sy
            };
            if !block.is_some_and(around) {
                *block = None;
            }
        }
    }

    /// `self.diff` = source − `self.pred`, for an `n`×`n` block.
    fn diff_from_prediction(&mut self, c: usize, x: u32, y: u32, n: usize) {
        let (block, source) = &mut self.sources[c];
        if *block != (x, y, n) {
            *block = (x, y, n);
            source.clear();
            let src = &self.src[c];
            for row in src.samples[y as usize * src.width + x as usize..]
                .chunks(src.width)
                .take(n)
            {
                source.extend_from_slice(&row[..n]);
            }
        }
        for ((d, &v), &p) in self.diff.iter_mut().zip(&*source).zip(&self.pred) {
            *d = v - p;
        }
    }

    /// The `count` most promising luma intra modes of a block, best first, by SATD and estimated
    /// mode bits: a coarse search over the 35 modes, refined around the best angle, plus the
    /// most probable modes (cheap to signal).
    fn choose_modes(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        mpm: [u8; 3],
        count: usize,
    ) -> Vec<u8> {
        let n = 1usize << log2_size;
        let mut costs: Vec<(f64, u8)> = Vec::with_capacity(20);
        let eval = |enc: &mut Self, costs: &mut Vec<(f64, u8)>, mode: u8| {
            if costs.iter().any(|&(_, m)| m == mode) {
                return;
            }
            enc.predict(0, x0, y0, log2_size, mode);
            let bits = match mpm.iter().position(|&m| m == mode) {
                Some(0) => 2.0,
                Some(_) => 3.0,
                None => 6.0,
            };
            costs.push((
                satd(&enc.diff[..n * n], n) as f64 + enc.sqrt_lambda * bits,
                mode,
            ));
        };
        for &mode in [0, 1, 2, 6, 10, 14, 18, 22, 26, 30, 34].iter().chain(&mpm) {
            eval(self, &mut costs, mode);
        }
        let best_angle = costs
            .iter()
            .filter(|&&(_, m)| m >= 2)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map_or(26, |&(_, m)| m);
        for mode in [
            best_angle.saturating_sub(2),
            best_angle.saturating_sub(1),
            best_angle + 1,
            best_angle + 2,
        ] {
            if (2..=34).contains(&mode) {
                eval(self, &mut costs, mode);
            }
        }
        let cheapest = costs.iter().fold(f64::MAX, |min, c| min.min(c.0));
        self.last_satd = cheapest / f64::from(1u32 << (2 * log2_size)) / self.sqrt_lambda;
        // Only modes whose estimate is close to the best one are worth coding for real. Slow
        // keeps a wider margin: Medium is 11% faster for about 0.4% larger photos.
        let factor = if self.speed == SpeedPreset::Slow {
            1.25
        } else {
            1.12
        };
        let limit = cheapest * factor;
        // Selected one by one: they are few, a sort takes longer.
        let mut modes = Vec::with_capacity(count);
        while modes.len() < count {
            let best = (0..costs.len()).min_by(|&a, &b| costs[a].0.total_cmp(&costs[b].0));
            match best {
                Some(i) if costs[i].0 <= limit => {
                    modes.push(costs[i].1);
                    costs[i].0 = f64::INFINITY;
                }
                _ => break,
            }
        }
        modes
    }

    /// Computes the residual levels of one transform block and reconstructs it.
    fn transform_block(&mut self, c: usize, x: u32, y: u32, log2_size: u8, mode: u8) -> Tb {
        self.predict(c, x, y, log2_size, mode);
        if self.lossless {
            // Transquant bypass: the levels are the residual samples themselves, and the
            // decoder adds them to the prediction without a transform.
            let n = 1usize << log2_size;
            let levels = if self.diff[..n * n].iter().all(|&d| d == 0) {
                Vec::new()
            } else {
                self.diff[..n * n].to_vec()
            };
            self.reconstruct(c, x, y, log2_size, mode, &levels, false);
            return Tb {
                c,
                x,
                y,
                log2_size,
                mode,
                levels,
                transform_skip: false,
                sse: 0.0,
            };
        }
        let weight = if c == 0 {
            self.luma_weight(x, y, log2_size)
        } else {
            1.0
        };
        let w = if c == 0 {
            f64::from(weight)
        } else {
            self.chroma_weight()
        };
        let levels = self.quantize(c, log2_size, mode, false, weight);
        let sse = self.distortion(c, x, y, log2_size, mode, &levels, false);
        let tb = Tb {
            c,
            x,
            y,
            log2_size,
            mode,
            levels,
            transform_skip: false,
            sse: sse as f64 * w,
        };
        if log2_size != 2 || !tb.coded() || !TRANSFORM_SKIP || !self.tries_transform_skip(c) {
            return tb;
        }
        // 4×4 blocks can also code the residual without transform, which suits sharp edges
        // (text, graphics): keep the cheaper in rate and distortion.
        self.ts_trials.0 += 1;
        let levels = self.quantize(c, 2, mode, true, weight);
        if levels.is_empty() {
            return tb;
        }
        let sse = self.distortion(c, x, y, 2, mode, &levels, true);
        let skip = Tb {
            levels,
            transform_skip: true,
            sse: sse as f64 * w,
            ..tb
        };
        if self.tb_cost(&skip) < self.tb_cost(&tb) {
            self.ts_trials.1 += 1;
            self.kinds[3] += 1;
            skip
        } else {
            if !self.deferred {
                self.reconstruct(c, x, y, 2, mode, &tb.levels, false);
            }
            tb
        }
    }

    /// The sum of squared errors of a block just quantized: from its reconstruction or, in
    /// deferred trials, estimated in the transform domain without reconstructing it.
    #[allow(clippy::too_many_arguments)]
    fn distortion(
        &mut self,
        c: usize,
        x: u32,
        y: u32,
        log2_size: u8,
        mode: u8,
        levels: &[i32],
        transform_skip: bool,
    ) -> i64 {
        let n = 1usize << log2_size;
        // Only luma is estimated: on chroma, whose errors weigh more in RGB, the estimate made
        // worse choices on graphics (measured).
        if !self.deferred || c > 0 {
            return self.reconstruct(c, x, y, log2_size, mode, levels, transform_skip);
        }
        if levels.is_empty() {
            // The reconstruction is the prediction.
            return self.diff[..n * n].iter().map(|&d| i64::from(d * d)).sum();
        }
        // The transforms preserve energy: the errors of the levels, in quantization steps.
        let step2 = if c == 0 {
            self.step2_luma
        } else {
            self.step2_chroma
        };
        let error: f64 = self.exact[..n * n]
            .iter()
            .zip(levels)
            .map(|(&e, &l)| {
                let d = f64::from(e) - f64::from(l);
                d * d
            })
            .sum();
        (error * step2).round() as i64
    }

    /// Reconstructs the blocks of a tree coded in a deferred trial.
    fn reconstruct_tree(&mut self, tree: &TNode) {
        let (blocks, chroma) = match tree {
            TNode::Leaf(luma, chroma) => (std::slice::from_ref(luma), chroma),
            TNode::Split(..) => unreachable!("deferred trials code whole blocks"),
        };
        for tb in blocks.iter().chain(chroma.iter().flatten()) {
            self.reconstruct_tb(tb);
        }
    }

    /// Reconstructs a transform block already coded.
    fn reconstruct_tb(&mut self, tb: &Tb) {
        self.predict(tb.c, tb.x, tb.y, tb.log2_size, tb.mode);
        self.reconstruct(
            tb.c,
            tb.x,
            tb.y,
            tb.log2_size,
            tb.mode,
            &tb.levels,
            tb.transform_skip,
        );
    }

    /// Rate-distortion cost of a coded transform block: its distortion and the estimated bits of
    /// its residual.
    fn tb_cost(&mut self, tb: &Tb) -> f64 {
        let (point, contexts) = (self.log.checkpoint(), self.ctx);
        let start = self.log.bit_count();
        self.residual_coding(tb);
        let bits = self.log.bit_count() - start;
        self.log.restore(&point);
        self.ctx = contexts;
        tb.sse + self.lambda * bits
    }

    /// Transforms (unless `transform_skip`) and quantizes the residual in `self.diff`, with
    /// rate-distortion optimized levels, their distortion being multiplied by `weight`; returns
    /// the levels, or nothing when all are zero.
    fn quantize(
        &mut self,
        c: usize,
        log2_size: u8,
        mode: u8,
        transform_skip: bool,
        weight: f32,
    ) -> Vec<i32> {
        let n = 1usize << log2_size;
        let mut coeffs = std::mem::take(&mut self.coeffs);
        let qp = if c == 0 { self.qp_luma } else { self.qp_c };
        let bd = self.bit_depth;
        if transform_skip {
            // The scale of the transforms' output: 2^(15 - bit depth - log2 size).
            let shift = 15 - u32::from(bd) - u32::from(log2_size);
            for (o, &d) in coeffs[..n * n].iter_mut().zip(&self.diff[..n * n]) {
                *o = d << shift;
            }
        } else {
            let dst = c == 0 && log2_size == 2 && !self.inter_block;
            forward_transform(
                &self.diff[..n * n],
                log2_size,
                dst,
                bd,
                &mut coeffs[..n * n],
            );
        }
        let mut exact = std::mem::take(&mut self.exact);
        // Fast optimizes the levels of luma only, where most of the bits are.
        let simple = self.speed == SpeedPreset::Fast && c > 0;
        let has_levels = quantize_levels(
            &mut coeffs[..n * n],
            log2_size,
            qp,
            bd,
            Some(&mut exact[..n * n]),
        );
        if simple {
            let levels = &mut coeffs[..n * n];
            if has_levels {
                let scan = scan_type(log2_size, c == 0 || self.csx == 1, mode);
                hide_signs(
                    levels,
                    &exact[..n * n],
                    log2_size,
                    scan,
                    self.sdh_rate / weight,
                    n * n / 16,
                );
            }
            self.exact = exact;
            let levels = if has_levels && levels.iter().any(|&v| v != 0) {
                levels.to_vec()
            } else {
                Vec::new()
            };
            self.coeffs = coeffs;
            return levels;
        }
        if !has_levels && exact[..n * n].iter().all(|&level| level.abs() < 0.5) {
            self.exact = exact;
            self.coeffs = coeffs;
            return Vec::new();
        }
        // 4:4:4 chroma scan follows the luma rules at 8×8 too (§7.4.9.11).
        let scan = scan_type(log2_size, c == 0 || self.csx == 1, mode);
        // λ in units of the squared quantization step, 2^((QP - 4) / 3).
        let lambda = if c == 0 {
            self.rdoq_lambda_luma
        } else {
            self.rdoq_lambda_chroma
        } / weight;
        let levels = &mut coeffs[..n * n];
        let last = rdoq(
            levels,
            &exact[..n * n],
            log2_size,
            c == 0,
            scan,
            &self.ctx,
            lambda,
            &mut self.rdoq,
        );
        // Sign hiding keeps the first level of each sub-block: a coded block stays coded.
        let levels = match last {
            Some(last) => {
                hide_signs(
                    levels,
                    &exact[..n * n],
                    log2_size,
                    scan,
                    self.sdh_rate / weight,
                    last / 16 + 1,
                );
                levels.to_vec()
            }
            None => Vec::new(),
        };
        self.exact = exact;
        self.coeffs = coeffs;
        levels
    }

    /// Reconstructs a block (the prediction in `self.pred` plus the residual of `levels`, if
    /// any) as the decoder will; returns its sum of squared errors.
    #[allow(clippy::too_many_arguments)]
    fn reconstruct(
        &mut self,
        c: usize,
        x: u32,
        y: u32,
        log2_size: u8,
        mode: u8,
        levels: &[i32],
        transform_skip: bool,
    ) -> i64 {
        let n = 1usize << log2_size;
        let mut rows = 0;
        let mut columns = [0i32; 32]; // the levels of each column, merged
        for (r, row) in levels.chunks_exact(n).enumerate() {
            let mut any = 0;
            for (column, &v) in columns.iter_mut().zip(row) {
                *column |= v;
                any |= v;
            }
            if any != 0 {
                rows = r + 1;
            }
        }
        let cols = columns.iter().rposition(|&v| v != 0).map_or(0, |i| i + 1);
        let (sx, sy) = if c == 0 { (1, 1) } else { (self.csx, self.csy) };
        let (sx, sy, size) = (sx as u32, sy as u32, n as u32);
        self.forget_references(x * sx, y * sy, size * sx, size * sy);
        let prediction = std::mem::take(&mut self.pred);
        self.recon.reconstruct(
            &TransformBlock {
                c_idx: c as u8,
                x,
                y,
                log2_size,
                intra_mode: mode,
                coeffs: (!levels.is_empty()).then_some(levels),
                scaled: false,
                coeff_bounds: (cols as u8, rows as u8),
                transform_skip,
                transquant_bypass: self.lossless,
                explicit_rdpcm: None,
                inter: self.inter_block,
                qp_y: self.qp,
                cu_qp_offset: 0,
                res_scale_val: 0,
            },
            &prediction,
        );
        self.pred = prediction;
        self.block_sse(c, x, y, n)
    }

    /// Sum of squared errors of a reconstructed block against the source.
    fn block_sse(&self, c: usize, x: u32, y: u32, n: usize) -> i64 {
        let stride = self.recon.frame.widths[c] as usize;
        let rec = &self.recon.frame.planes[c];
        let src = &self.src[c];
        let mut sse = 0i64;
        for row in 0..n {
            let r = (y as usize + row) * stride + x as usize;
            let s = (y as usize + row) * src.width + x as usize;
            let mut row_sse = 0i64;
            for (&sv, &rv) in src.samples[s..s + n].iter().zip(&rec[r..r + n]) {
                let d = sv - i32::from(rv);
                row_sse += i64::from(d * d);
            }
            sse += row_sse;
        }
        sse
    }

    /// Chooses the chroma prediction mode of a coding unit (or prediction block) whose luma
    /// mode is `luma_mode`: returns `intra_chroma_pred_mode` (4 = same as luma) and the mode it
    /// gives. `luma` is the position and size of the luma block the chroma belongs to, `(xc,
    /// yc)` the position of the chroma block and `log2_c` its size.
    #[allow(clippy::too_many_arguments)]
    fn choose_chroma_mode(
        &mut self,
        luma: (u32, u32, u32),
        xc: u32,
        yc: u32,
        log2_c: u8,
        luma_mode: u8,
        luma_coded: bool,
    ) -> (u8, u8) {
        let n = 1usize << log2_c;
        let mut costs = Vec::with_capacity(5);
        for syntax in [4u8, 0, 1, 2, 3] {
            let mode = match syntax {
                4 => luma_mode,
                s => {
                    let m = [0, 26, 10, 1][usize::from(s)];
                    if m == luma_mode { 34 } else { m }
                }
            };
            let mut cost = self.sqrt_lambda * if syntax == 4 { 1.0 } else { 3.0 };
            let predicted = self.chroma_mode(mode);
            for c in 1..=2 {
                self.predict(c, xc, yc, log2_c, predicted);
                cost += satd(&self.diff[..n * n], n) as f64;
            }
            costs.push((cost, syntax, mode));
        }
        costs.sort_by(|a, b| a.0.total_cmp(&b.0));
        if self.speed == SpeedPreset::Fast {
            return (costs[0].1, costs[0].2);
        }
        let tried = match self.speed {
            SpeedPreset::Fast | SpeedPreset::Fastest => 1,
            SpeedPreset::Medium | SpeedPreset::Thorough => 2,
            SpeedPreset::Slow => 3,
        };
        // The best few by SATD are coded (as one transform block per component), and the
        // cheapest in rate and distortion is kept.
        let log2_tb = log2_c.min(self.max_chroma_log2());
        let (x0, y0, size) = luma;
        let start = self.snapshot(x0, y0, size, luma_coded, self.log.checkpoint());
        let contexts = self.ctx;
        let mut best = (f64::MAX, costs[0].1, costs[0].2);
        for (i, &(_, syntax, mode)) in costs.iter().take(tried).enumerate() {
            if i > 0 {
                self.restore(x0, y0, size, &start);
            }
            let bits = self.log.bit_count();
            self.bin(ctx::INTRA_CHROMA_PRED_MODE, syntax != 4);
            if syntax != 4 {
                self.log.encode_bypass_bits(0, 2);
            }
            let mut d = 0.0;
            // A call of `chroma_blocks` covers a square, or two stacked ones in 4:2:2.
            let step = 1u32 << log2_tb;
            let tall = if self.is_422() { 2 } else { 1 };
            for y in (yc..yc + tall * (1 << log2_c)).step_by((tall * step) as usize) {
                for x in (xc..xc + (1 << log2_c)).step_by(step as usize) {
                    for tb in self
                        .unit_chroma_blocks(x, y, log2_tb, mode)
                        .into_iter()
                        .flatten()
                    {
                        self.bin(ctx::CBF_CHROMA, tb.coded());
                        if tb.coded() {
                            self.residual_coding(&tb);
                        }
                        d += tb.sse;
                    }
                }
            }
            let j = d + self.lambda * (self.log.bit_count() - bits);
            self.ctx = contexts;
            if j < best.0 {
                best = (j, syntax, mode);
            }
        }
        self.restore(x0, y0, size, &start);
        self.recycle(start);
        (best.1, best.2)
    }

    /// Chroma transform blocks at a chroma position, if the picture has chroma, in coding
    /// order: Cb then Cr. In 4:2:2 a chroma block is twice as high as wide and each component
    /// has two square blocks, the top one then the bottom one (§7.3.8.10); `mode` is mapped to
    /// the 4:2:2 chroma prediction mode (Table 8-3).
    fn chroma_blocks(&mut self, xc: u32, yc: u32, log2_size: u8, mode: u8) -> Option<Vec<Tb>> {
        if !self.chroma {
            return None;
        }
        let mode = self.chroma_mode(mode);
        let halves = if self.is_422() { 2 } else { 1 };
        let n = 1u32 << log2_size;
        let mut tbs = Vec::with_capacity(2 * halves);
        for c in 1..=2 {
            for half in 0..halves {
                tbs.push(self.transform_block(c, xc, yc + half as u32 * n, log2_size, mode));
            }
        }
        Some(tbs)
    }

    /// Like [`chroma_blocks`](Self::chroma_blocks), reusing the blocks of an earlier trial of the
    /// coding unit if any. Those that cover the whole unit only depend on the chroma mode: the
    /// contexts and the neighbours are those of the start of the unit.
    fn unit_chroma_blocks(&mut self, xc: u32, yc: u32, log2_size: u8, mode: u8) -> Option<Vec<Tb>> {
        let block = (xc, yc, log2_size);
        let steady = self.steady_transform_skip();
        let known = self.unit_chroma.iter().find(|known| {
            let same_trials = steady.is_some() && steady == known.steady;
            known.block == block && known.mode == mode && (log2_size > 2 || same_trials)
        });
        if let Some(known) = known {
            let (trials, wins) = known.ts_trials;
            self.ts_trials.0 += trials;
            self.ts_trials.1 += wins;
            self.kinds[3] += wins as usize;
            let tbs = known.tbs.clone();
            // Nothing reads the reconstruction of deferred trials.
            if !self.deferred {
                for tb in &tbs {
                    self.reconstruct_tb(tb);
                }
            }
            return Some(tbs);
        }
        let (trials, wins) = self.ts_trials;
        let tbs = self.chroma_blocks(xc, yc, log2_size, mode)?;
        // Deferred trials code units whole.
        if self.deferred {
            self.unit_chroma.push(UnitChroma {
                block,
                mode,
                tbs: tbs.clone(),
                steady,
                ts_trials: (self.ts_trials.0 - trials, self.ts_trials.1 - wins),
            });
        }
        Some(tbs)
    }

    /// Whether 4×4 blocks are tried without transform, if the next two blocks cannot change it.
    fn steady_transform_skip(&self) -> Option<bool> {
        let (trials, wins) = self.ts_trials;
        if !self.tries_transform_skip(1) {
            Some(false)
        } else if trials + 2 < 256 || wins * 32 >= trials + 2 {
            Some(true)
        } else {
            None
        }
    }

    /// Whether 4×4 blocks of component `c` are tried without transform: while it wins often enough
    /// (graphics, text), not on photos where it hardly does. Fast tries luma only.
    fn tries_transform_skip(&self, c: usize) -> bool {
        (c == 0 || self.speed != SpeedPreset::Fast)
            && (self.ts_trials.0 < 256 || self.ts_trials.1 * 32 >= self.ts_trials.0)
    }

    /// Whether the chroma is 4:2:2.
    fn is_422(&self) -> bool {
        self.chroma && self.csx == 2 && self.csy == 1
    }

    /// The chroma prediction mode used for `mode` (`IntraPredModeC`): in 4:2:2, mapped by
    /// Table 8-3 to the half-width chroma block.
    fn chroma_mode(&self, mode: u8) -> u8 {
        const MAP_422: [u8; 35] = [
            0, 1, 2, 2, 2, 2, 3, 5, 7, 8, 10, 12, 13, 15, 17, 18, 19, 20, 21, 22, 23, 23, 24, 24,
            25, 25, 26, 27, 27, 28, 28, 29, 29, 30, 31,
        ];
        if self.is_422() {
            MAP_422[usize::from(mode)]
        } else {
            mode
        }
    }

    /// `coding_unit()`: tries the best few prediction modes with one transform for the whole
    /// block, then the best of them with four transforms, and (for the smallest blocks) four 4×4
    /// prediction blocks, and keeps the cheapest. Returns the distortion and whether there is
    /// any residual.
    fn coding_unit(&mut self, x0: u32, y0: u32, log2_size: u8, depth: u8) -> (f64, bool) {
        let size = 1u32 << log2_size;
        let start_bits = self.log.bit_count();
        let start = self.snapshot(x0, y0, size, false, self.log.checkpoint());
        // In a P picture, the inter codings first: skipped with each merge candidate, then a
        // searched motion vector. The best one is kept to compare with intra.
        let mut skip: Option<(f64, f64, Snapshot, bool)> = None;
        if self.inter_slice {
            let mut keep = |enc: &mut Self, d: f64, is_skip: bool| {
                if enc.lossless && d > 0.0 {
                    enc.restore(x0, y0, size, &start);
                    return;
                }
                let j = d + enc.lambda * (enc.log.bit_count() - start_bits);
                if skip.as_ref().is_none_or(|b| j < b.0) {
                    let after = enc.log.checkpoint_since(&start.log);
                    let snapshot = enc.snapshot(x0, y0, size, true, after);
                    if let Some(old) = skip.replace((j, d, snapshot, is_skip)) {
                        enc.recycle(old.2);
                    }
                }
                enc.restore(x0, y0, size, &start);
            };
            let candidates = self.merge_candidates(x0, y0, size);
            for &(idx, motion) in &candidates {
                let d = self.code_skip(x0, y0, log2_size, depth, idx, motion);
                keep(self, d, true);
            }
            // Merge with a residual: the same candidates, but correcting the prediction error.
            // The candidate that predicts best is not always the cheapest once corrected, so
            // every one is tried (top 2 in Fast). 4:2:2 chroma trees are not handled (see
            // `code_amvp`).
            if !self.is_422() {
                let merge_limit = if self.speed == SpeedPreset::Fast {
                    2
                } else {
                    candidates.len()
                };
                for &(idx, motion) in candidates.iter().take(merge_limit) {
                    match self.code_merge(x0, y0, log2_size, depth, idx, motion) {
                        Some(d) => keep(self, d, false),
                        None => self.restore(x0, y0, size, &start),
                    }
                }
            }
            let g = Self::geom(x0, y0, size);
            let l0 = self.search_amvp(0, &g, &candidates);
            let l1 = if self.b_slice {
                self.search_amvp(1, &g, &candidates)
            } else {
                None
            };
            let mut try_amvp = |motion: Motion, flags: [bool; 2], mvds: [[i32; 2]; 2]| {
                let d = self
                    .code_amvp(x0, y0, log2_size, depth, motion, flags, mvds, false)
                    .expect("always coded without residual");
                keep(self, d, false);
                // With a residual (4:2:2 chroma trees are not handled).
                if !self.is_422() {
                    match self.code_amvp(x0, y0, log2_size, depth, motion, flags, mvds, true) {
                        Some(d) => keep(self, d, false),
                        None => self.restore(x0, y0, size, &start),
                    }
                }
            };
            if let Some((mv0, flag0, mvd0)) = l0 {
                try_amvp(Motion::l0(mv0, 0), [flag0, false], [mvd0, [0, 0]]);
            }
            if let Some((mv1, flag1, mvd1)) = l1 {
                try_amvp(
                    Motion {
                        mv: [[0, 0], mv1],
                        ref_idx: [-1, 0],
                    },
                    [false, flag1],
                    [[0, 0], mvd1],
                );
                if let Some((mv0, flag0, mvd0)) = l0 {
                    try_amvp(
                        Motion {
                            mv: [mv0, mv1],
                            ref_idx: [0, 0],
                        },
                        [flag0, flag1],
                        [mvd0, mvd1],
                    );
                }
            }
            // Partitions 2N×N, N×2N and the asymmetric pairs (AMP): two prediction blocks with
            // a motion each, at the cost of one transform tree split (interSplitFlag) and a
            // coded `rqt_root_cbf`. Only above the smallest coding units, where the extra
            // syntax pays for itself. 4:2:2 chroma trees are not handled, like the residual
            // paths above.
            if self.references[0].is_some() && log2_size > LOG2_MIN_CB && !self.is_422() {
                let parts: &[PartMode] = if self.speed == SpeedPreset::Fast {
                    &[PartMode::Part2NxN, PartMode::PartNx2N]
                } else {
                    &[
                        PartMode::Part2NxN,
                        PartMode::PartNx2N,
                        PartMode::Part2NxnU,
                        PartMode::Part2NxnD,
                        PartMode::PartnLx2N,
                        PartMode::PartnRx2N,
                    ]
                };
                for &part_mode in parts {
                    let d = self
                        .code_partition(x0, y0, log2_size, depth, part_mode, false)
                        .expect("always coded without residual");
                    keep(self, d, false);
                    match self.code_partition(x0, y0, log2_size, depth, part_mode, true) {
                        Some(d) => keep(self, d, false),
                        None => self.restore(x0, y0, size, &start),
                    }
                }
            }
        }
        let mpm = self.mpm_candidates(x0, y0);
        let mode_count = match self.speed {
            SpeedPreset::Fast | SpeedPreset::Fastest => 1,
            SpeedPreset::Medium | SpeedPreset::Thorough => 4,
            SpeedPreset::Slow => 6,
        };
        let modes = match self.mode_cache.take() {
            Some((key, modes)) if key == (x0, y0, log2_size) => modes,
            _ => self.choose_modes(x0, y0, log2_size.min(LOG2_MAX_TB), mpm, mode_count),
        };
        self.chroma_choice = None;
        self.unit_chroma.clear();

        // (cost, distortion, kind, mode, residual, snapshot after coding)
        let mut best = None;
        let mut current = None; // what the encoder state holds now
        type Best = Option<(f64, f64, CuKind, u8, bool, Snapshot, Option<TNode>)>;
        let try_kind = |enc: &mut Self,
                        best: &mut Best,
                        current: &mut Option<(CuKind, u8)>,
                        kind: CuKind,
                        mode: u8| {
            if current.is_some() {
                enc.restore(x0, y0, size, &start);
            }
            // Whole blocks have one transform block per component, which no other block of the
            // trial predicts from: they are reconstructed only if chosen. Lossless blocks are
            // reconstructed as they are coded.
            // Not in 4:2:2: there the bottom chroma block of a transform unit is predicted from
            // the top one, whose neighbours count as available only once the luma block is
            // reconstructed.
            enc.deferred =
                !enc.lossless && !enc.is_422() && kind == CuKind::Whole && log2_size <= LOG2_MAX_TB;
            let (d, residual, deferred) = enc.code_cu(x0, y0, log2_size, depth, kind, mode);
            enc.deferred = false;
            *current = Some((kind, mode));
            let j = d + enc.lambda * (enc.log.bit_count() - start_bits);
            if best.as_ref().is_none_or(|b| j < b.0) {
                let after = enc.log.checkpoint_since(&start.log);
                // A deferred coding is reconstructed if chosen.
                let snapshot = enc.snapshot_with((x0, y0, size), true, deferred.is_none(), after);
                if let Some(old) = best.replace((j, d, kind, mode, residual, snapshot, deferred)) {
                    enc.recycle(old.5);
                }
            }
        };
        for &mode in &modes {
            try_kind(self, &mut best, &mut current, CuKind::Whole, mode);
        }
        let (_, _, _, mode, residual, _, _) = best.as_ref().expect("a mode was tried");
        // A prediction good enough to need no residual, or cheap enough, is not improved by
        // smaller blocks.
        let per_pixel = best.as_ref().map_or(0.0, |b| b.0) / (self.lambda * f64::from(size * size));
        let small_thresh = if self.speed == SpeedPreset::Fast {
            small_blocks_threshold(log2_size) * 2.5
        } else {
            small_blocks_threshold(log2_size)
        };
        if *residual && log2_size <= LOG2_MAX_TB && per_pixel >= small_thresh {
            let mode = *mode;
            try_kind(self, &mut best, &mut current, CuKind::SplitTransform, mode);
            // Where split transforms win, the next modes may win with them too.
            if self.speed != SpeedPreset::Fast
                && best.as_ref().is_some_and(|b| b.2 == CuKind::SplitTransform)
            {
                for &m in modes.iter().filter(|&&m| m != mode).take(2) {
                    try_kind(self, &mut best, &mut current, CuKind::SplitTransform, m);
                }
            }
            // Four 4×4 prediction blocks rarely win where split transforms lost, unless the 8×8
            // block costs much more than usual: Medium tries them only then (13% faster, no
            // measurable loss on photos).
            let four = match self.speed {
                SpeedPreset::Fast | SpeedPreset::Fastest => {
                    best.as_ref().is_some_and(|b| b.2 == CuKind::SplitTransform)
                }
                SpeedPreset::Medium | SpeedPreset::Thorough => {
                    best.as_ref().is_some_and(|b| b.2 == CuKind::SplitTransform)
                        || per_pixel >= small_thresh * 8.0
                }
                SpeedPreset::Slow => true,
            };
            if log2_size == LOG2_MIN_CB && four {
                try_kind(self, &mut best, &mut current, CuKind::FourBlocks, mode);
            }
        }
        let (j_intra, d, kind, mode, residual, snapshot, deferred) =
            best.expect("a mode was tried");
        if let Some((j_inter, d_inter, inter_snapshot, is_skip)) = skip {
            if j_inter <= j_intra {
                self.restore(x0, y0, size, &inter_snapshot);
                self.recycle(inter_snapshot);
                self.recycle(snapshot);
                self.recycle(start);
                if is_skip {
                    self.skipped_cus += 1;
                } else {
                    self.inter_cus += 1;
                }
                return (d_inter, false);
            }
            self.recycle(inter_snapshot);
        }
        self.kinds[kind as usize] += 1;
        if current != Some((kind, mode)) {
            self.restore(x0, y0, size, &snapshot);
        }
        if let Some(tree) = deferred {
            self.reconstruct_tree(&tree);
        }
        self.recycle(snapshot);
        self.recycle(start);
        (d, residual)
    }

    /// Codes a coding unit of the given kind, with `mode` for 2N×2N prediction; returns its
    /// distortion and whether it has any residual.
    fn code_cu(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        depth: u8,
        kind: CuKind,
        mode: u8,
    ) -> (f64, bool, Option<TNode>) {
        let size = 1u32 << log2_size;
        self.fill_grid(x0, y0, size, Some(depth), None);
        let four = kind == CuKind::FourBlocks;

        // Prediction modes and transform blocks, in decoding order: each block is predicted
        // from the ones reconstructed before it.
        let mut parts: Vec<(u8, [u8; 3])> = Vec::new(); // (mode, MPM candidates)
        // `intra_chroma_pred_mode` and the chroma mode: one per prediction block in 4:4:4
        // PART_NxN, one per coding unit otherwise.
        let mut chroma_syntaxes: Vec<(u8, u8)> = Vec::new();
        let tree = if four {
            let half = size / 2;
            let log2_half = log2_size - 1;
            let mut blocks = Vec::new();
            for i in 0..4u32 {
                let (x, y) = (x0 + (i % 2) * half, y0 + (i / 2) * half);
                let mpm = self.mpm_candidates(x, y);
                let (mode, luma) = self.small_block(x, y, mpm);
                parts.push((mode, mpm));
                let mut node = TNode::Leaf(luma, None);
                if self.chroma && self.csx == 1 {
                    // 4:4:4: each prediction block has its own chroma block, at full
                    // resolution, and its own chroma mode. It is reconstructed right after the
                    // luma block, as the decoder does: the availability of the neighbouring
                    // samples seen by the next prediction depends on it.
                    let choice = self.choose_chroma_mode((x, y, half), x, y, log2_half, mode, true);
                    chroma_syntaxes.push(choice);
                    let chroma = self.chroma_blocks(x, y, log2_half, choice.1);
                    if let TNode::Leaf(_, slot) = &mut node {
                        *slot = chroma;
                    }
                }
                blocks.push(node);
            }
            if self.chroma && self.csx != 1 {
                let (xc, yc) = self.chroma_pos(x0, y0);
                let choice =
                    self.choose_chroma_mode((x0, y0, size), xc, yc, log2_half, parts[0].0, true);
                chroma_syntaxes.push(choice);
            }
            // In 4:2:0, the four 4×4 luma blocks share their parent's chroma blocks, coded
            // after the last of them.
            let chroma = if self.chroma && self.csx != 1 {
                let (xc, yc) = self.chroma_pos(x0, y0);
                self.unit_chroma_blocks(xc, yc, log2_half, chroma_syntaxes[0].1)
            } else {
                None
            };
            TNode::Split(blocks, chroma)
        } else {
            let mpm = self.mpm_candidates(x0, y0);
            self.fill_grid(x0, y0, size, None, Some(mode));
            parts.push((mode, mpm));
            if self.chroma {
                // The chroma mode is chosen once per coding unit, with its first luma mode, and
                // kept for the other luma modes tried when it can still be signalled.
                let (xc, yc) = self.chroma_pos(x0, y0);
                let log2_c = self.chroma_log2(log2_size).min(LOG2_MAX_TB);
                let choice = match self.chroma_choice {
                    Some(chosen) => chroma_syntax(chosen, mode),
                    None => {
                        let choice =
                            self.choose_chroma_mode((x0, y0, size), xc, yc, log2_c, mode, false);
                        self.chroma_choice = Some(choice.1);
                        choice
                    }
                };
                chroma_syntaxes.push(choice);
            }
            let chroma = chroma_syntaxes.first().map_or(1, |c| c.1);
            if kind == CuKind::Whole && log2_size <= LOG2_MAX_TB {
                self.transform_leaf(x0, y0, log2_size, mode, chroma)
            } else {
                self.split_tree(x0, y0, log2_size, mode, chroma, 1)
            }
        };

        // Syntax: part_mode, the luma modes, the chroma modes, then the transform tree.
        if self.lossless {
            // The PPS enables the flag only for lossless streams.
            self.bin(ctx::CU_TRANSQUANT_BYPASS_FLAG, true);
        }
        if self.inter_slice {
            // Not skipped, and intra.
            let inc = self.skip_ctx(x0, y0);
            self.bin(ctx::CU_SKIP_FLAG + inc, false);
            self.bin(ctx::PRED_MODE_FLAG, true);
        }
        if log2_size == LOG2_MIN_CB {
            self.bin(ctx::PART_MODE, !four); // 1: PART_2Nx2N, 0: PART_NxN
        }
        for &(mode, mpm) in &parts {
            self.bin(ctx::PREV_INTRA_LUMA_PRED_FLAG, mpm.contains(&mode));
        }
        for &(mode, mpm) in &parts {
            match mpm.iter().position(|&m| m == mode) {
                Some(i) => {
                    // mpm_idx: truncated unary, maximum 2.
                    self.log.encode_bypass(u8::from(i > 0));
                    if i > 0 {
                        self.log.encode_bypass(u8::from(i > 1));
                    }
                }
                None => {
                    let below = mpm.iter().filter(|&&m| m < mode).count() as u8;
                    self.log.encode_bypass_bits(u32::from(mode - below), 5);
                }
            }
        }
        for &(syntax, _) in &chroma_syntaxes {
            // intra_chroma_pred_mode: 0 for "as luma", else 1 and two bypass bits.
            self.bin(ctx::INTRA_CHROMA_PRED_MODE, syntax != 4);
            if syntax != 4 {
                self.log.encode_bypass_bits(u32::from(syntax), 2);
            }
        }
        self.write_tree(&tree, log2_size, 0, (true, true), four);

        self.recon.coding_unit(&CodingUnit {
            x: x0,
            y: y0,
            log2_size,
            part_nxn: four,
            transquant_bypass: self.lossless,
            pcm: false,
            intra: true,
            qp_y: self.qp,
        });
        let (sse, residual) = (tree.sse(), tree.residual());
        (sse, residual, self.deferred.then_some(tree))
    }

    /// A 4×4 luma prediction block of an N×N coding unit: tries the few best modes by SATD
    /// and keeps the one with the cheapest rate-distortion cost (mode, cbf and residual).
    fn small_block(&mut self, x: u32, y: u32, mpm: [u8; 3]) -> (u8, Tb) {
        let modes = self.choose_modes(x, y, 2, mpm, 5);
        let start = (modes.len() > 1).then(|| self.snapshot(x, y, 4, false, self.log.checkpoint()));
        let mut best: Option<(f64, u8, Tb, Snapshot)> = None;
        for &mode in &modes {
            let Some(start) = &start else { break };
            if best.is_some() {
                self.restore(x, y, 4, start);
            }
            self.fill_grid(x, y, 4, None, Some(mode));
            let tb = self.transform_block(0, x, y, 2, mode);
            let contexts = self.ctx;
            let bits = self.log.bit_count();
            self.bin(ctx::PREV_INTRA_LUMA_PRED_FLAG, mpm.contains(&mode));
            match mpm.iter().position(|&m| m == mode) {
                Some(i) => self.log.encode_bypass_bits(0, 1 + u32::from(i > 0)),
                None => self.log.encode_bypass_bits(0, 5),
            }
            self.bin(ctx::CBF_LUMA, tb.coded());
            if tb.coded() {
                self.residual_coding(&tb);
            }
            let j = tb.sse + self.lambda * (self.log.bit_count() - bits);
            self.log.restore(&start.log);
            self.ctx = contexts;
            if best.as_ref().is_none_or(|b| j < b.0) {
                let after = self.snapshot(x, y, 4, true, self.log.checkpoint());
                if let Some(old) = best.replace((j, mode, tb, after)) {
                    self.recycle(old.3);
                }
            }
        }
        if let Some(start) = start {
            self.recycle(start);
        }
        match best {
            Some((_, mode, tb, after)) => {
                self.restore(x, y, 4, &after);
                self.recycle(after);
                (mode, tb)
            }
            None => {
                let mode = modes[0];
                self.fill_grid(x, y, 4, None, Some(mode));
                (mode, self.transform_block(0, x, y, 2, mode))
            }
        }
    }

    /// One transform unit: the luma block and, from 8×8 luma up in 4:2:0 (always in 4:4:4), its
    /// chroma blocks.
    fn transform_leaf(&mut self, x: u32, y: u32, log2_size: u8, mode: u8, chroma: u8) -> TNode {
        let luma = self.transform_block(0, x, y, log2_size, mode);
        let chroma = if self.chroma && (log2_size > 2 || self.csx == 1) {
            let log2_c = self.chroma_log2(log2_size);
            let (xc, yc) = self.chroma_pos(x, y);
            self.unit_chroma_blocks(xc, yc, log2_c, chroma)
        } else {
            None
        };
        TNode::Leaf(luma, chroma)
    }

    /// A block split into four transform trees at `depth`; in 4:2:0, the 4×4 luma blocks share
    /// the chroma blocks of their parent.
    fn split_tree(
        &mut self,
        x0: u32,
        y0: u32,
        log2_size: u8,
        mode: u8,
        chroma: u8,
        depth: u8,
    ) -> TNode {
        let half = 1u32 << (log2_size - 1);
        let mut blocks = Vec::with_capacity(4);
        for i in 0..4u32 {
            let (x, y) = (x0 + (i % 2) * half, y0 + (i / 2) * half);
            blocks.push(self.transform_tree(x, y, log2_size - 1, mode, chroma, depth));
        }
        let chroma = if self.chroma && self.csx == 2 && log2_size == 3 {
            let (xc, yc) = self.chroma_pos(x0, y0);
            self.unit_chroma_blocks(xc, yc, 2, chroma)
        } else {
            None
        };
        TNode::Split(blocks, chroma)
    }

    /// A transform tree below the root: one transform unit or, when it has residual worth
    /// coding more finely and is cheaper that way, four.
    fn transform_tree(
        &mut self,
        x: u32,
        y: u32,
        log2_size: u8,
        mode: u8,
        chroma: u8,
        depth: u8,
    ) -> TNode {
        if log2_size == 2 || depth == MAX_TU_DEPTH {
            return self.transform_leaf(x, y, log2_size, mode, chroma);
        }
        let size = 1u32 << log2_size;
        let start = self.snapshot(x, y, size, false, self.log.checkpoint());
        let leaf = self.transform_leaf(x, y, log2_size, mode, chroma);
        if !leaf.residual() {
            self.recycle(start);
            return leaf;
        }
        let whole = self.tree_cost(&leaf, log2_size, depth);
        if whole / (self.lambda * f64::from(size * size)) < small_blocks_threshold(log2_size) {
            self.recycle(start);
            return leaf;
        }
        let after = self.snapshot(x, y, size, true, self.log.checkpoint());
        self.restore(x, y, size, &start);
        self.recycle(start);
        let split = self.split_tree(x, y, log2_size, mode, chroma, depth + 1);
        let tree = if self.tree_cost(&split, log2_size, depth) < whole {
            split
        } else {
            self.restore(x, y, size, &after);
            leaf
        };
        self.recycle(after);
        tree
    }

    /// The rate-distortion cost of a transform tree, its syntax estimated and then discarded.
    fn tree_cost(&mut self, tree: &TNode, log2_size: u8, depth: u8) -> f64 {
        let (point, contexts, cu_qp_delta_coded) =
            (self.log.checkpoint(), self.ctx, self.cu_qp_delta_coded);
        let start = self.log.bit_count();
        self.write_tree(tree, log2_size, depth, (true, true), false);
        let bits = self.log.bit_count() - start;
        self.log.restore(&point);
        self.ctx = contexts;
        self.cu_qp_delta_coded = cu_qp_delta_coded;
        tree.sse() + self.lambda * bits
    }

    /// `transform_tree()` (§7.3.8.8) of a coded tree: split flags, cbfs and residuals.
    /// `parent` holds the chroma cbfs of the parent, `intra_split` whether the coding unit has
    /// four prediction blocks.
    fn write_tree(
        &mut self,
        tree: &TNode,
        log2_size: u8,
        depth: u8,
        parent: (bool, bool),
        intra_split: bool,
    ) {
        // The split is inferred for 4×4 prediction blocks and blocks larger than 32×32.
        if (3..=LOG2_MAX_TB).contains(&log2_size)
            && depth < MAX_TU_DEPTH + u8::from(intra_split)
            && !(intra_split && depth == 0)
        {
            let split = matches!(tree, TNode::Split(..));
            self.bin(
                ctx::SPLIT_TRANSFORM_FLAG + usize::from(5 - log2_size),
                split,
            );
        }
        let cbf = (tree.chroma_cbf(0), tree.chroma_cbf(1));
        // 4:4:4 chroma has a transform block at every node, 4×4 ones included; 4:2:0 only from
        // 8×8 luma up (4×4 luma blocks share their parent's).
        if self.chroma && (log2_size > 2 || self.csx == 1) {
            // In 4:2:2, a node whose chroma blocks are its own (not split, or 8×8 luma split
            // into 4×4 blocks) has one flag per square block, the top one then the bottom one.
            let own = match tree {
                TNode::Leaf(_, c) => c.as_ref(),
                TNode::Split(_, c) if log2_size == 3 => c.as_ref(),
                TNode::Split(..) => None,
            };
            for (k, parent_cbf) in [(0, parent.0), (1, parent.1)] {
                if depth != 0 && !parent_cbf {
                    continue;
                }
                match own.filter(|_| self.is_422()) {
                    Some(tbs) => {
                        for tb in tbs.iter().filter(|tb| tb.c == k + 1) {
                            self.bin(ctx::CBF_CHROMA + usize::from(depth), tb.coded());
                        }
                    }
                    None => {
                        let coded = if k == 0 { cbf.0 } else { cbf.1 };
                        self.bin(ctx::CBF_CHROMA + usize::from(depth), coded);
                    }
                }
            }
        }
        let chroma = match tree {
            TNode::Split(blocks, chroma) => {
                for block in blocks {
                    self.write_tree(block, log2_size - 1, depth + 1, cbf, intra_split);
                }
                chroma
            }
            TNode::Leaf(luma, chroma) => {
                self.bin(ctx::CBF_LUMA + usize::from(depth == 0), luma.coded());
                if luma.coded() || (log2_size == 2 && self.csx != 1 && (parent.0 || parent.1)) {
                    self.maybe_write_cu_qp_delta();
                }
                if luma.coded() {
                    self.residual_coding(luma);
                }
                chroma
            }
        };
        // Chroma of 4×4 luma blocks comes after the last of them.
        for tb in chroma.iter().flatten().filter(|tb| tb.coded()) {
            self.maybe_write_cu_qp_delta();
            self.residual_coding(tb);
        }
    }

    /// `residual_coding()` (§7.3.8.11) of the levels in `self.coeffs[c]`, which has at least one
    /// non-zero level: the mirror of the decoder's parsing.
    fn residual_coding(&mut self, tb: &Tb) {
        let (coeffs, c, log2_size, intra_mode) = (&tb.levels[..], tb.c, tb.log2_size, tb.mode);
        if TRANSFORM_SKIP && log2_size == 2 && !self.lossless {
            // Not signalled with transquant bypass (and the PPS disables it for lossless).
            let ctx = if c == 0 {
                ctx::TRANSFORM_SKIP_FLAG_LUMA
            } else {
                ctx::TRANSFORM_SKIP_FLAG_CHROMA
            };
            self.bin(ctx, tb.transform_skip);
        }
        let luma = c == 0;
        let scan = scan_type(log2_size, luma || self.csx == 1, intra_mode);
        let log2_sb = log2_size - 2;
        let sb_scan = scan_order(log2_sb, scan);
        let positions = scan_positions(log2_size, scan);

        // Last significant coefficient, in scan order.
        let last_index =
            last_level(coeffs, log2_size, scan).expect("the block has a non-zero level");
        let (last_sb, last_pos) = (last_index >> 4, last_index & 15);
        let (_, x, y) = positions[last_index];
        let mut last = [u32::from(x), u32::from(y)];
        if scan == ScanType::Vertical {
            last.swap(0, 1);
        }
        self.last_sig_coeff(last, log2_size, luma);

        let sb_width = 1usize << log2_sb;
        let mut coded_sb = 0u64;
        let mut greater1_ctx_state: u8 = 1;
        let csbf_c_off = if luma { 0 } else { 2 };
        let g1_c_off = if luma { 0 } else { 16 };
        let g2_c_off = if luma { 0 } else { 4 };
        for i in (0..=last_sb).rev() {
            let (xs, ys) = sb_scan[i];
            let (xs, ys) = (usize::from(xs), usize::from(ys));
            let sb_pos = &positions[i * 16..i * 16 + 16];
            let right = if xs + 1 < sb_width {
                ((coded_sb >> (ys * 8 + xs + 1)) & 1) as u8
            } else {
                0
            };
            let below = if ys + 1 < sb_width {
                ((coded_sb >> ((ys + 1) * 8 + xs)) & 1) as u8
            } else {
                0
            };

            let mut sb_levels = [0i32; 16];
            let mut infer_sb_dc = false;
            if i < last_sb && i > 0 {
                let mut any_nz = 0i32;
                for (dst, &(idx, _, _)) in sb_levels.iter_mut().zip(sb_pos) {
                    let v = coeffs[usize::from(idx)];
                    *dst = v;
                    any_nz |= v;
                }
                let csbf_ctx = usize::from((right | below) != 0);
                let flag = any_nz != 0;
                self.bin(ctx::CODED_SUB_BLOCK_FLAG + csbf_ctx + csbf_c_off, flag);
                if !flag {
                    continue;
                }
                coded_sb |= 1u64 << (ys * 8 + xs);
                infer_sb_dc = true;
            } else {
                let end = if i == last_sb { last_pos + 1 } else { 16 };
                for (dst, &(idx, _, _)) in sb_levels[..end].iter_mut().zip(&sb_pos[..end]) {
                    *dst = coeffs[usize::from(idx)];
                }
                coded_sb |= 1u64 << (ys * 8 + xs);
            }

            // Significant positions, in decreasing scan position, and their levels.
            let mut sig = [0i32; 16];
            let mut sig_abs = [0i32; 16];
            let mut sig_pos = [0u8; 16];
            let mut n_sig = 0usize;
            if i == last_sb {
                let v = sb_levels[last_pos];
                sig[0] = v;
                sig_abs[0] = v.abs();
                sig_pos[0] = last_pos as u8;
                n_sig = 1;
            }

            let prev_csbf = right | (below << 1);
            let sig_ctxs = sig_ctx_table(log2_size, scan, luma, prev_csbf, xs + ys == 0);
            let start = if i == last_sb { last_pos } else { 16 };
            if start > 0 {
                for n in (1..start).rev() {
                    let v = sb_levels[n];
                    let nz = v != 0;
                    self.bin(ctx::SIG_COEFF_FLAG + usize::from(sig_ctxs[n]), nz);
                    // Without a branch, which no one can predict.
                    infer_sb_dc &= !nz;
                    sig[n_sig] = v;
                    sig_abs[n_sig] = v.abs();
                    sig_pos[n_sig] = n as u8;
                    n_sig += usize::from(nz);
                }
                // Position 0 (DC of the sub-block): inferred significant if all other levels were 0.
                let v0 = sb_levels[0];
                let nz0 = v0 != 0;
                if !infer_sb_dc {
                    self.bin(ctx::SIG_COEFF_FLAG + usize::from(sig_ctxs[0]), nz0);
                }
                if nz0 {
                    sig[n_sig] = v0;
                    sig_abs[n_sig] = v0.abs();
                    sig_pos[n_sig] = 0;
                    n_sig += 1;
                }
            }
            if n_sig == 0 {
                continue;
            }

            // coeff_abs_level_greater1_flag for the first 8, greater2 for the first > 1.
            let mut ctx_set = if i == 0 || !luma { 0 } else { 2 };
            if greater1_ctx_state == 0 {
                ctx_set += 1;
            }
            greater1_ctx_state = 1;
            let g1_base = ctx::COEFF_ABS_LEVEL_GREATER1_FLAG + ctx_set * 4 + g1_c_off;
            let mut g1_mask = 0u8;
            let mut first_g1 = usize::MAX;
            let g1_count = n_sig.min(8);
            for (k, &abs) in sig_abs[..g1_count].iter().enumerate() {
                let g1 = abs > 1;
                self.bin(g1_base + usize::from(greater1_ctx_state), g1);
                if g1 {
                    g1_mask |= 1u8 << k;
                    greater1_ctx_state = 0;
                    if first_g1 == usize::MAX {
                        first_g1 = k;
                    }
                } else if greater1_ctx_state > 0 && greater1_ctx_state < 3 {
                    greater1_ctx_state += 1;
                }
            }
            let mut greater2 = false;
            if first_g1 != usize::MAX {
                greater2 = sig_abs[first_g1] > 2;
                self.bin(
                    ctx::COEFF_ABS_LEVEL_GREATER2_FLAG + ctx_set + g2_c_off,
                    greater2,
                );
            }

            // Sign data hiding: the sign of the first level follows from the parity (not used
            // with transquant bypass, where the PPS disables it).
            let sign_hidden = !self.lossless && sig_pos[0] - sig_pos[n_sig - 1] > 3;
            let coded_signs = if sign_hidden { n_sig - 1 } else { n_sig };
            for &v in &sig[..coded_signs] {
                self.log.encode_bypass(u8::from(v < 0));
            }

            if first_g1 == usize::MAX && n_sig <= 8 {
                continue;
            }
            let mut rice = 0u32;
            for (k, &abs) in sig_abs[..n_sig].iter().enumerate() {
                let base = if k < 8 {
                    if (g1_mask & (1u8 << k)) == 0 {
                        continue;
                    }
                    if k == first_g1 {
                        if !greater2 {
                            continue;
                        }
                        3
                    } else {
                        2
                    }
                } else {
                    1
                };
                self.coeff_abs_level_remaining((abs - base) as u32, rice);
                if abs > 3 * (1 << rice) {
                    rice = (rice + 1).min(4);
                }
            }
        }
    }

    /// `last_sig_coeff_{x,y}_{prefix,suffix}` for the (scan-swapped) position `last`.
    fn last_sig_coeff(&mut self, last: [u32; 2], log2_size: u8, luma: bool) {
        let (ctx_offset, ctx_shift) = last_ctx(log2_size, luma);
        let c_max = (u32::from(log2_size) << 1) - 1;
        let parts = last.map(last_prefix);
        for (k, base) in [ctx::LAST_SIG_COEFF_X_PREFIX, ctx::LAST_SIG_COEFF_Y_PREFIX]
            .into_iter()
            .enumerate()
        {
            let prefix = parts[k].0;
            for i in 0..prefix.min(c_max) {
                self.bin(
                    base + usize::from(ctx_offset) + (i as usize >> ctx_shift),
                    true,
                );
            }
            if prefix < c_max {
                self.bin(
                    base + usize::from(ctx_offset) + (prefix as usize >> ctx_shift),
                    false,
                );
            }
        }
        for (_, suffix) in parts {
            if let Some((value, n)) = suffix {
                self.log.encode_bypass_bits(value, n);
            }
        }
    }

    /// `coeff_abs_level_remaining` (§9.3.3.11): Rice code, with an Exp-Golomb escape.
    #[inline]
    fn coeff_abs_level_remaining(&mut self, value: u32, rice: u32) {
        if value < (4 << rice) {
            let prefix = value >> rice;
            for _ in 0..prefix {
                self.log.encode_bypass(1);
            }
            self.log.encode_bypass(0);
            if rice > 0 {
                self.log.encode_bypass_bits(value & ((1 << rice) - 1), rice);
            }
        } else {
            let mut prefix = 4;
            while value >= (((2u32 << (prefix - 3)) + 2) << rice) {
                prefix += 1;
            }
            let base = ((1u32 << (prefix - 3)) + 2) << rice;
            for _ in 0..prefix {
                self.log.encode_bypass(1);
            }
            self.log.encode_bypass(0);
            self.log.encode_bypass_bits(value - base, prefix - 3 + rice);
        }
    }
}

/// `intra_chroma_pred_mode` giving chroma mode `chroma` with luma mode `luma`, and the chroma
/// mode it gives: `chroma` itself when possible, else the luma mode (`intra_chroma_pred_mode` 4).
fn chroma_syntax(chroma: u8, luma: u8) -> (u8, u8) {
    if chroma == luma {
        return (4, luma);
    }
    match [0, 26, 10, 1].iter().position(|&m| m == chroma) {
        Some(i) => (i as u8, chroma),
        // Mode 34 replaces a listed mode equal to the luma mode.
        None if chroma == 34 => match [0, 26, 10, 1].iter().position(|&m| m == luma) {
            Some(i) => (i as u8, 34),
            None => (4, luma),
        },
        None => (4, luma),
    }
}

/// Cost per pixel (in units of λ) of a whole block below which splitting it is not tried:
/// splits almost never win there (measured on photos and text).
fn split_threshold(log2_size: u8) -> f64 {
    if log2_size >= LOG2_MAX_TB {
        1.0 / 16.0
    } else {
        1.0 / 8.0
    }
}

/// Cost per pixel (in units of λ) of a coding unit below which split transforms and 4×4
/// blocks are not tried.
fn small_blocks_threshold(log2_size: u8) -> f64 {
    match log2_size {
        3 => 0.21,  // 2^-2.25
        4 => 0.088, // 2^-3.5
        _ => 0.044, // 2^-4.5
    }
}

/// Weight of chroma distortion against luma in rate-distortion decisions, for a horizontal chroma
/// subsampling factor and the chroma QP offset. Both share the bits between luma and colours
/// (measured on luma, SSIM, U, V and RGB, on photos and graphics).
fn chroma_weight(csx: usize, qp_offset: i32) -> f64 {
    match (csx, qp_offset) {
        (1, 1..) => 0.5,
        (1, _) => 1.0,
        _ => 1.5,
    }
}

/// λ is this times `2^((QP − 12) / 3)`: the value of the HM reference encoder for intra pictures.
const LAMBDA_FACTOR: f64 = 0.57;

/// Scan order of a block (§7.4.9.11): mode-dependent for small blocks, diagonal otherwise.
fn scan_type(log2_size: u8, luma: bool, intra_mode: u8) -> ScanType {
    if log2_size == 2 || (log2_size == 3 && luma) {
        match intra_mode {
            6..=14 => ScanType::Vertical,
            22..=30 => ScanType::Horizontal,
            _ => ScanType::Diagonal,
        }
    } else {
        ScanType::Diagonal
    }
}

impl MotionSource for Encoder<'_> {
    /// Availability of a neighbouring block (§6.4.2) and its motion. A neighbour inside the
    /// current coding unit (a partitioned one) is available, like the decoder's: the motion of
    /// the prediction block before it is in the grid.
    fn neighbour(&self, g: &PuGeom, xn: i64, yn: i64) -> Option<Motion> {
        if !self.recon.is_available(g.x, g.y, xn, yn) {
            return None;
        }
        let m = self.motion[self.grid(xn as u32, yn as u32)];
        m.is_inter().then_some(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use heifer_hevc_dec::decoder::{DecodeOptions, decode_picture};

    /// A deterministic test picture: gradients, sharp edges, a checkerboard and noise.
    fn test_picture(w: usize, h: usize, seed: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        let mut noise = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state % 41) as i32 - 20
        };
        let sample = |x: usize, y: usize, n: i32| -> u8 {
            let v = match (x * 4 / w.max(1), y * 3 / h.max(1)) {
                (0, _) => (x * 255 / w.max(1)) as i32,
                (1, 0) => {
                    if (x / 3 + y / 3) % 2 == 0 {
                        20
                    } else {
                        235
                    }
                }
                (1, _) => (y * 255 / h.max(1)) as i32,
                (2, _) => 128 + n * 3,
                _ => {
                    if x > y {
                        250
                    } else {
                        5
                    }
                }
            };
            v.clamp(0, 255) as u8
        };
        let y: Vec<u8> = (0..w * h).map(|i| sample(i % w, i / w, noise())).collect();
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let cb = (0..cw * ch)
            .map(|i| sample(i % cw * 2, i / cw * 2, noise() / 4).wrapping_add(7))
            .collect();
        let cr = (0..cw * ch)
            .map(|i| 255 - sample(i % cw * 2, i / cw * 2, 0))
            .collect();
        (y, cb, cr)
    }

    fn psnr(a: &[u16], b: &[u8]) -> f64 {
        let mse = a
            .iter()
            .zip(b)
            .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
            .sum::<f64>()
            / b.len() as f64;
        10.0 * (255.0 * 255.0 / mse.max(1e-9)).log10()
    }

    /// The plane of a decoded frame, cropped to `w × h`.
    fn crop(frame: &Frame, c: usize, w: usize, h: usize) -> Vec<u16> {
        let stride = frame.widths[c] as usize;
        (0..h)
            .flat_map(|y| frame.planes[c][y * stride..][..w].to_vec())
            .collect()
    }

    fn round_trip(w: usize, h: usize, qp: u8, monochrome: bool) -> f64 {
        let (y, cb, cr) = test_picture(w, h, (w * 31 + h) as u32);
        let wide = |p: &[u8]| p.iter().map(|&v| u16::from(v)).collect::<Vec<u16>>();
        let (y16, cb16, cr16) = (wide(&y), wide(&cb), wide(&cr));
        let planes = Planes16 {
            y: &y16,
            chroma: (!monochrome).then_some((&cb16[..], &cr16[..])),
            bit_depth: 8,
        };
        let config = EncoderConfig {
            qp,
            ..EncoderConfig::default()
        };
        let (picture, recon, kinds) = encode_with_reconstruction(
            w as u32,
            h as u32,
            planes,
            &CodingOptions {
                chroma_format: if monochrome {
                    ChromaFormat::Monochrome
                } else {
                    ChromaFormat::Chroma420
                },
                lossless: false,
            },
            &config,
        )
        .unwrap();
        KINDS.with(|k| {
            for (total, n) in k.borrow_mut().iter_mut().zip(kinds) {
                *total += n;
            }
        });
        let stream = picture.annex_b();

        // Without in-loop filters, the decoder reproduces the encoder's reconstruction exactly.
        let options = DecodeOptions::new()
            .with_skip_loop_filters(true)
            .with_verify_hash(false)
            .with_max_pixels(0);
        let unfiltered = decode_picture(&stream, options).unwrap();
        let unit = if monochrome { 1 } else { 2 };
        assert_eq!(
            (unfiltered.widths[0], unfiltered.heights[0]),
            (
                (w as u32).next_multiple_of(unit),
                (h as u32).next_multiple_of(unit)
            )
        );
        assert_eq!(
            (picture.width, picture.height),
            (unfiltered.widths[0], unfiltered.heights[0])
        );
        let components = if monochrome { 1 } else { 3 };
        for c in 0..components {
            let (cw, ch) = (
                unfiltered.widths[c] as usize,
                unfiltered.heights[c] as usize,
            );
            assert_eq!(
                crop(&unfiltered, c, cw, ch),
                crop(&recon, c, cw, ch),
                "component {c}"
            );
        }

        let frame = decode_picture(&stream, DecodeOptions::default()).unwrap();
        let p = psnr(&crop(&frame, 0, w, h), &y);
        if !monochrome {
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let p_cb = psnr(&crop(&frame, 1, cw, ch), &cb);
            let p_cr = psnr(&crop(&frame, 2, cw, ch), &cr);
            assert!(
                p_cb.min(p_cr) > p.min(40.0) - 8.0,
                "{w}×{h}: {p:.1} {p_cb:.1} {p_cr:.1} dB"
            );
        }
        p
    }

    thread_local! {
        static KINDS: std::cell::RefCell<[usize; 4]> = const { std::cell::RefCell::new([0; 4]) };
    }

    #[test]
    fn every_kind_of_coding_unit_round_trips() {
        // The decoder reproduces the reconstruction (checked in `round_trip`) whatever the
        // encoder chose: make sure it chose every kind of coding unit, and transform skip.
        KINDS.with(|k| *k.borrow_mut() = [0; 4]);
        for qp in [10, 22, 34] {
            round_trip(96, 80, qp, false);
            round_trip(48, 40, qp, true);
        }
        let kinds = KINDS.with(|k| *k.borrow());
        assert!(kinds.iter().all(|&n| n > 0), "{kinds:?}");
    }

    #[test]
    fn round_trip_sizes() {
        for (w, h) in [(1, 1), (8, 8), (17, 9), (64, 64), (100, 37), (33, 130)] {
            let p = round_trip(w, h, 22, false);
            assert!(p > 34.0, "{w}×{h}: PSNR {p:.1} dB");
        }
    }

    #[test]
    fn round_trip_monochrome() {
        assert!(round_trip(70, 45, 22, true) > 34.0);
    }

    #[test]
    fn quality_follows_qp() {
        let p: Vec<f64> = [4, 22, 37, 51]
            .iter()
            .map(|&qp| round_trip(96, 64, qp, false))
            .collect();
        assert!(p.windows(2).all(|w| w[0] > w[1]), "{p:?}");
        assert!(p[0] > 45.0, "{p:?}");
    }

    #[test]
    fn ten_bit_round_trip() {
        // A smooth 10-bit gradient (which 8 bits would turn into steps), with some texture.
        let (w, h) = (100usize, 70usize);
        let sample = |x: usize, y: usize, k: usize| -> u16 {
            let v = 64 + x * 8 + y * 2 + if (x / 5 + y / 7 + k) % 3 == 0 { 12 } else { 0 };
            v.min(1023) as u16
        };
        let y: Vec<u16> = (0..w * h).map(|i| sample(i % w, i / w, 0)).collect();
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let cb: Vec<u16> = (0..cw * ch)
            .map(|i| 300 + sample(i % cw, i / cw, 1) / 3)
            .collect();
        let cr: Vec<u16> = (0..cw * ch)
            .map(|i| 700 - sample(i % cw, i / cw, 2) / 4)
            .collect();
        for qp in [4u8, 22, 37] {
            let planes = Planes16 {
                y: &y,
                chroma: Some((&cb, &cr)),
                bit_depth: 10,
            };
            let config = EncoderConfig {
                qp,
                ..EncoderConfig::default()
            };
            let (picture, recon, _) = encode_with_reconstruction(
                w as u32,
                h as u32,
                planes,
                &CodingOptions {
                    chroma_format: ChromaFormat::Chroma420,
                    lossless: false,
                },
                &config,
            )
            .unwrap();
            assert_eq!(picture.profile_idc, 2, "Main 10");
            let stream = picture.annex_b();
            let options = DecodeOptions::new()
                .with_skip_loop_filters(true)
                .with_verify_hash(false)
                .with_max_pixels(0);
            let unfiltered = decode_picture(&stream, options).unwrap();
            assert_eq!(unfiltered.bit_depth, [10, 10]);
            for c in 0..3 {
                let (cw, ch) = (
                    unfiltered.widths[c] as usize,
                    unfiltered.heights[c] as usize,
                );
                assert_eq!(
                    crop(&unfiltered, c, cw, ch),
                    crop(&recon, c, cw, ch),
                    "QP {qp}, component {c}"
                );
            }
            let frame = decode_picture(&stream, DecodeOptions::default()).unwrap();
            let decoded = crop(&frame, 0, w, h);
            let mse = decoded
                .iter()
                .zip(&y)
                .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
                .sum::<f64>()
                / (w * h) as f64;
            let psnr = 10.0 * (1023.0f64.powi(2) / mse.max(1e-9)).log10();
            assert!(
                psnr > if qp == 4 { 50.0 } else { 36.0 },
                "QP {qp}: {psnr:.1} dB"
            );
        }
    }

    /// A deterministic 4:4:4 picture: gradients, edges and noise on all three components.
    fn test_picture_444(w: usize, h: usize, seed: u32, bit_depth: u8) -> [Vec<u16>; 3] {
        let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        let mut noise = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state % 63) as i32 - 31
        };
        let max = (1i32 << bit_depth) - 1;
        let scale = max / 255;
        let plane = |k: usize, noise: &mut dyn FnMut() -> i32| -> Vec<u16> {
            (0..w * h)
                .map(|i| {
                    let (x, y) = (i % w, i / w);
                    let v = match (x * 3 / w.max(1), y * 3 / h.max(1)) {
                        (0, _) => (x * 255 / w.max(1)) as i32,
                        (1, _) => (y * 255 / h.max(1)) as i32,
                        (2, 0) => {
                            if (x / 2 + y / 2) % 2 == 0 {
                                30
                            } else {
                                225
                            }
                        }
                        (_, 0) => 128 + noise() * 2,
                        (_, _) => 255 - (x + y) as i32 * 255 / (w + h) as i32,
                    } + k as i32 * 9;
                    (v * scale).clamp(0, max) as u16
                })
                .collect()
        };
        [
            plane(0, &mut noise),
            plane(1, &mut noise),
            plane(2, &mut noise),
        ]
    }

    #[test]
    fn flat_blocks_weigh_more_than_busy_ones() {
        // 40×32: the left half of the first group is busy, the rest is flat.
        let luma: Vec<u16> = (0..40 * 32u32)
            .map(|i| {
                let busy = i % 40 < 16;
                if busy && (i + i / 40) % 2 == 0 {
                    255
                } else {
                    0
                }
            })
            .collect();
        let (qps, weights) = aq_qps_grid(&luma, (40, 32), 8, 30, 32, (2, 1), 1.3);
        assert!(qps[0] > qps[1]);
        assert_eq!(weights.len(), 8 * 4);
        assert!(weights[0] < 1.0 && weights[2] > 1.0);
        // Alone in its group, and outside the picture.
        assert_eq!((weights[4], weights[5]), (1.0, 1.0));
    }

    #[test]
    fn chroma_offset_of_444_follows_the_detail() {
        let noise: Vec<u16> = (0..32 * 32u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 25) as u16)
            .collect();
        let flat = vec![128u16; 32 * 32];
        let offset = |y, c, format, lossless| {
            let details = [y, c, c].map(|p: &Vec<u16>| Detail::of(p, 32, 32));
            chroma_qp_offset(&details, 8, &CodingOptions::new(format, lossless))
        };
        assert_eq!(offset(&noise, &flat, ChromaFormat::Chroma444, false), 3);
        assert_eq!(offset(&flat, &noise, ChromaFormat::Chroma444, false), -1);
        assert_eq!(offset(&noise, &flat, ChromaFormat::Chroma444, true), 0);
        assert_eq!(offset(&noise, &flat, ChromaFormat::Chroma420, false), 0);
    }

    #[test]
    fn round_trip_444() {
        for (w, h) in [(1, 1), (7, 5), (16, 16), (64, 48), (100, 37), (33, 130)] {
            let [y, cb, cr] = test_picture_444(w, h, (w * 17 + h) as u32, 8);
            let planes = Planes16 {
                y: &y,
                chroma: Some((&cb, &cr)),
                bit_depth: 8,
            };
            let config = EncoderConfig {
                qp: 22,
                ..EncoderConfig::default()
            };
            let options = CodingOptions {
                chroma_format: ChromaFormat::Chroma444,
                lossless: false,
            };
            let (picture, recon, _) =
                encode_with_reconstruction(w as u32, h as u32, planes, &options, &config).unwrap();
            assert_eq!(picture.profile_idc, 4, "Format Range Extensions");
            assert_eq!(picture.chroma_format, 3);
            assert_eq!((picture.width, picture.height), (w as u32, h as u32));
            let stream = picture.annex_b();

            let unfiltered = decode_picture(
                &stream,
                DecodeOptions::new()
                    .with_skip_loop_filters(true)
                    .with_verify_hash(false)
                    .with_max_pixels(0),
            )
            .unwrap();
            assert_eq!(unfiltered.chroma_format, 3);
            for c in 0..3 {
                let (cw, ch) = (
                    unfiltered.widths[c] as usize,
                    unfiltered.heights[c] as usize,
                );
                assert_eq!(
                    crop(&unfiltered, c, cw, ch),
                    crop(&recon, c, cw, ch),
                    "{w}×{h}, component {c}"
                );
            }

            let frame = decode_picture(&stream, DecodeOptions::default()).unwrap();
            let psnr = |c: usize, src: &[u16]| -> f64 {
                let (cw, ch) = (frame.widths[c] as usize, frame.heights[c] as usize);
                let decoded = crop(&frame, c, cw, ch);
                let mse = decoded
                    .iter()
                    .zip(src)
                    .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
                    .sum::<f64>()
                    / src.len() as f64;
                10.0 * (255.0f64.powi(2) / mse.max(1e-9)).log10()
            };
            let p = [psnr(0, &y), psnr(1, &cb), psnr(2, &cr)];
            assert!(
                p.iter().all(|&p| p > 34.0),
                "{w}×{h}: {:.1} {:.1} {:.1} dB",
                p[0],
                p[1],
                p[2]
            );
        }
    }

    #[test]
    fn round_trip_422() {
        for (w, h) in [
            (1, 1),
            (7, 5),
            (16, 16),
            (64, 48),
            (100, 37),
            (33, 130),
            (96, 80),
        ] {
            for (qp, bit_depth) in [(10, 8), (22, 8), (34, 8), (22, 10)] {
                let [y, cb444, cr444] = test_picture_444(w, h, (w * 23 + h) as u32, bit_depth);
                // Half-width chroma: every other column.
                let cw = w.div_ceil(2);
                let half = |p: &[u16]| -> Vec<u16> {
                    (0..cw * h)
                        .map(|i| p[(i / cw) * w + (i % cw) * 2])
                        .collect()
                };
                let (cb, cr) = (half(&cb444), half(&cr444));
                let planes = Planes16 {
                    y: &y,
                    chroma: Some((&cb, &cr)),
                    bit_depth,
                };
                let config = EncoderConfig {
                    qp,
                    ..EncoderConfig::default()
                };
                let options = CodingOptions {
                    chroma_format: ChromaFormat::Chroma422,
                    lossless: false,
                };
                let (picture, recon, _) =
                    encode_with_reconstruction(w as u32, h as u32, planes, &options, &config)
                        .unwrap();
                assert_eq!(picture.profile_idc, 4, "Format Range Extensions");
                assert_eq!(picture.chroma_format, 2);
                let stream = picture.annex_b();

                // The decoder reproduces the encoder's reconstruction exactly.
                let unfiltered = decode_picture(
                    &stream,
                    DecodeOptions::new()
                        .with_skip_loop_filters(true)
                        .with_verify_hash(false)
                        .with_max_pixels(0),
                )
                .unwrap();
                assert_eq!(unfiltered.chroma_format, 2);
                for c in 0..3 {
                    let (cw, ch) = (
                        unfiltered.widths[c] as usize,
                        unfiltered.heights[c] as usize,
                    );
                    assert_eq!(
                        crop(&unfiltered, c, cw, ch),
                        crop(&recon, c, cw, ch),
                        "{w}×{h} QP {qp} {bit_depth}-bit, component {c}"
                    );
                }

                let frame = decode_picture(&stream, DecodeOptions::default()).unwrap();
                let max = f64::from((1u32 << bit_depth) - 1);
                let psnr = |c: usize, src: &[u16], width: usize| -> f64 {
                    let decoded = crop(&frame, c, width, h);
                    let mse = decoded
                        .iter()
                        .zip(src)
                        .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
                        .sum::<f64>()
                        / src.len() as f64;
                    10.0 * (max.powi(2) / mse.max(1e-9)).log10()
                };
                let p = [psnr(0, &y, w), psnr(1, &cb, cw), psnr(2, &cr, cw)];
                let floor = if qp >= 34 { 28.0 } else { 34.0 };
                assert!(
                    p.iter().all(|&p| p > floor),
                    "{w}×{h} QP {qp}: {:.1} {:.1} {:.1} dB",
                    p[0],
                    p[1],
                    p[2]
                );
            }
        }
    }

    #[test]
    fn lossless_444_and_monochrome_are_exact() {
        for (w, h) in [(1, 1), (8, 8), (17, 9), (64, 64), (100, 37)] {
            for bit_depth in [8u8, 10] {
                let [y, cb, cr] = test_picture_444(w, h, (w * 13 + h) as u32, bit_depth);
                let planes = Planes16 {
                    y: &y,
                    chroma: Some((&cb, &cr)),
                    bit_depth,
                };
                let options = CodingOptions {
                    chroma_format: ChromaFormat::Chroma444,
                    lossless: true,
                };
                let (picture, recon, _) = encode_with_reconstruction(
                    w as u32,
                    h as u32,
                    planes,
                    &options,
                    &EncoderConfig::default(),
                )
                .unwrap();
                assert_eq!(picture.profile_idc, 4);
                let stream = picture.annex_b();
                let frame = decode_picture(&stream, DecodeOptions::default()).unwrap();
                for c in 0..3 {
                    let src = [&y, &cb, &cr][c];
                    assert_eq!(
                        crop(&frame, c, w, h),
                        crop(&recon, c, w, h),
                        "{w}×{h}, {bit_depth} bits, component {c}"
                    );
                    assert_eq!(
                        &crop(&frame, c, w, h)[..],
                        &src[..],
                        "{w}×{h}, {bit_depth} bits, component {c}: not lossless"
                    );
                }
            }

            // Monochrome, e.g. an alpha channel.
            let [y, _, _] = test_picture_444(w, h, (w + h * 3) as u32, 8);
            let planes = Planes16 {
                y: &y,
                chroma: None,
                bit_depth: 8,
            };
            let options = CodingOptions {
                chroma_format: ChromaFormat::Monochrome,
                lossless: true,
            };
            let (picture, ..) = encode_with_reconstruction(
                w as u32,
                h as u32,
                planes,
                &options,
                &EncoderConfig::default(),
            )
            .unwrap();
            let frame = decode_picture(
                &picture.annex_b(),
                DecodeOptions::new()
                    .with_skip_loop_filters(true)
                    .with_verify_hash(false)
                    .with_max_pixels(0),
            )
            .unwrap();
            assert_eq!(crop(&frame, 0, w, h), y, "{w}×{h}: monochrome not lossless");
        }
    }

    #[test]
    fn rejects_invalid_input() {
        let y = [0u8; 4];
        let planes = Planes {
            y: &y,
            chroma: None,
        };
        let config = EncoderConfig::default();
        assert!(encode_picture(0, 4, planes, &config).is_err());
        assert!(encode_picture(3, 1, planes, &config).is_err());
        assert!(encode_picture(2, 2, planes, &EncoderConfig { qp: 52, ..config }).is_err());
        let big = [1024u16; 4];
        let planes16 = Planes16 {
            y: &big,
            chroma: None,
            bit_depth: 10,
        };
        assert!(encode_picture16(2, 2, planes16, &config).is_err());
        let planes16 = Planes16 {
            y: &big,
            chroma: None,
            bit_depth: 12,
        };
        assert!(encode_picture16(2, 2, planes16, &config).is_err());
    }

    /// Encodes `pictures` (8-bit 4:2:0 planes of `w`×`h`) as an IDR picture then P pictures,
    /// each predicted from the previous reconstruction. Returns the Annex B stream and the
    /// encoder's reconstructions, cropped to the picture.
    fn encode_sequence_stream(
        w: usize,
        h: usize,
        pictures: &[(Vec<u8>, Vec<u8>, Vec<u8>)],
        qp: u8,
    ) -> (Vec<u8>, Vec<[Vec<u16>; 3]>, Vec<usize>) {
        let options = CodingOptions::default();
        let config = EncoderConfig {
            qp,
            ..EncoderConfig::default()
        };
        let wide = |p: &[u8]| p.iter().map(|&v| u16::from(v)).collect::<Vec<u16>>();
        let mut stream = Vec::new();
        let mut recons = Vec::new();
        let mut sizes = Vec::new();
        let mut reference: Option<(Frame, MotionField)> = None;
        for (poc, (y, cb, cr)) in pictures.iter().enumerate() {
            let (y, cb, cr) = (wide(y), wide(cb), wide(cr));
            let planes = Planes16 {
                y: &y,
                chroma: Some((&cb, &cr)),
                bit_depth: 8,
            };
            let kind = match &reference {
                None => Kind::SequenceIdr { reorder_pics: 0 },
                Some((frame, motion)) => Kind::P {
                    poc: poc as u32,
                    ref_poc: poc as i32 - 1,
                    reference: frame,
                    ref_motion: Some(motion),
                    reorder_pics: 0,
                },
            };
            let (picture, recon, motion, _) =
                encode_kind(w as u32, h as u32, planes, &options, &config, kind).unwrap();
            if poc == 0 {
                for nal in &picture.parameter_sets {
                    stream.extend_from_slice(&[0, 0, 0, 1]);
                    stream.extend_from_slice(nal);
                }
            }
            for nal in &picture.slices {
                stream.extend_from_slice(&[0, 0, 0, 1]);
                stream.extend_from_slice(nal);
            }
            sizes.push(picture.slices.iter().map(Vec::len).sum());
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            recons.push([
                crop(&recon, 0, w, h),
                crop(&recon, 1, cw, ch),
                crop(&recon, 2, cw, ch),
            ]);
            reference = Some((recon, motion));
        }
        (stream, recons, sizes)
    }

    /// Decodes `stream` and checks every picture against the encoder's reconstruction.
    fn check_sequence(stream: &[u8], recons: &[[Vec<u16>; 3]]) {
        let mut decoder = heifer_hevc_dec::SequenceDecoder::new(DecodeOptions::new());
        let units = heifer_hevc_dec::access_units(stream);
        assert_eq!(units.len(), recons.len());
        for (n, unit) in units.into_iter().enumerate() {
            let frame = decoder.decode(unit).unwrap();
            for c in 0..3 {
                let (cw, ch) = (frame.widths[c] as usize, frame.heights[c] as usize);
                assert!(
                    crop(&frame, c, cw, ch) == recons[n][c],
                    "picture {n}, plane {c}"
                );
            }
        }
    }

    #[test]
    fn a_still_scene_is_coded_with_skipped_blocks() {
        let (w, h) = (96, 72);
        let picture = test_picture(w, h, 11);
        let pictures = vec![picture.clone(), picture.clone(), picture];
        let (stream, recons, sizes) = encode_sequence_stream(w, h, &pictures, 30);
        if let Ok(path) = std::env::var("HEIFER_DUMP_P") {
            std::fs::write(path, &stream).unwrap();
        }
        check_sequence(&stream, &recons);
        // The P pictures copy the first one: a few bytes against hundreds.
        assert!(
            sizes[1] * 20 < sizes[0] && sizes[2] * 20 < sizes[0],
            "{sizes:?}"
        );
        eprintln!("slice sizes: {sizes:?}");
    }

    #[test]
    fn p_pictures_decode_as_the_encoder_reconstructs_them() {
        let (w, h) = (96, 72);
        let pictures: Vec<_> = (0..3).map(|n| test_picture(w, h, 7 + n)).collect();
        let (stream, recons, _) = encode_sequence_stream(w, h, &pictures, 30);
        let mut decoder =
            heifer_hevc_dec::SequenceDecoder::new(DecodeOptions::new().with_verify_hash(true));
        let units = heifer_hevc_dec::access_units(&stream);
        assert_eq!(units.len(), 3);
        for (n, unit) in units.into_iter().enumerate() {
            let frame = decoder.decode(unit).unwrap();
            for c in 0..3 {
                let (cw, ch) = (frame.widths[c] as usize, frame.heights[c] as usize);
                assert_eq!(
                    crop(&frame, c, cw, ch),
                    recons[n][c],
                    "picture {n}, plane {c}"
                );
            }
        }
    }

    #[test]
    fn p_pictures_monochrome_decode_as_the_encoder_reconstructs_them() {
        let (w, h) = (64usize, 48usize);
        let pictures: Vec<Vec<u16>> = (0..4)
            .map(|n| {
                (0..w * h)
                    .map(|i| {
                        let (x, y) = (i % w, i / w);
                        (((x + 3 * n) * 5 + y * 7) % 220) as u16
                    })
                    .collect()
            })
            .collect();
        let mut enc = SequenceEncoder::new(
            w as u32,
            h as u32,
            CodingOptions {
                chroma_format: ChromaFormat::Monochrome,
                lossless: false,
            },
            EncoderConfig {
                qp: 28,
                ..EncoderConfig::default()
            },
            30,
        );
        let mut decoder =
            heifer_hevc_dec::SequenceDecoder::new(DecodeOptions::new().with_verify_hash(true));
        for (n, y) in pictures.iter().enumerate() {
            let planes = Planes16 {
                y,
                chroma: None,
                bit_depth: 8,
            };
            let (picture, keyframe) = enc.encode(planes).unwrap();
            assert_eq!(keyframe, n == 0);
            let frame = decoder.decode(&picture.annex_b()).unwrap();
            assert_eq!(frame.chroma_format, 0);
            assert_eq!(crop(&frame, 0, w, h).len(), w * h);
        }
    }

    #[test]
    fn p_pictures_422_decode_as_the_encoder_reconstructs_them() {
        // 4:2:2 P pictures: merge with a residual is left out there (its chroma tree is not
        // handled, like AMVP with a residual), so this covers the skip and AMVP paths.
        let (w, h) = (64usize, 48usize);
        let cw = w.div_ceil(2);
        let pictures: Vec<[Vec<u16>; 3]> = (0..3)
            .map(|n| {
                let [y, cb, cr] = test_picture_444(w, h, 5 + n, 8);
                let half = |p: &[u16]| -> Vec<u16> {
                    (0..cw * h)
                        .map(|i| p[(i / cw) * w + (i % cw) * 2])
                        .collect()
                };
                [y, half(&cb), half(&cr)]
            })
            .collect();
        let options = CodingOptions {
            chroma_format: ChromaFormat::Chroma422,
            lossless: false,
        };
        let config = EncoderConfig {
            qp: 30,
            ..EncoderConfig::default()
        };
        let mut stream = Vec::new();
        let mut recons = Vec::new();
        let mut reference: Option<(Frame, MotionField)> = None;
        for (poc, [y, cb, cr]) in pictures.iter().enumerate() {
            let planes = Planes16 {
                y,
                chroma: Some((cb, cr)),
                bit_depth: 8,
            };
            let kind = match &reference {
                None => Kind::SequenceIdr { reorder_pics: 0 },
                Some((frame, motion)) => Kind::P {
                    poc: poc as u32,
                    ref_poc: poc as i32 - 1,
                    reference: frame,
                    ref_motion: Some(motion),
                    reorder_pics: 0,
                },
            };
            let (picture, recon, motion, _) =
                encode_kind(w as u32, h as u32, planes, &options, &config, kind).unwrap();
            if poc == 0 {
                for nal in &picture.parameter_sets {
                    stream.extend_from_slice(&[0, 0, 0, 1]);
                    stream.extend_from_slice(nal);
                }
            }
            for nal in &picture.slices {
                stream.extend_from_slice(&[0, 0, 0, 1]);
                stream.extend_from_slice(nal);
            }
            recons.push([
                crop(&recon, 0, w, h),
                crop(&recon, 1, cw, h),
                crop(&recon, 2, cw, h),
            ]);
            reference = Some((recon, motion));
        }
        check_sequence(&stream, &recons);
    }

    #[test]
    fn skipped_and_intra_blocks_side_by_side() {
        // The left half stays, the right half changes: skipped blocks next to intra blocks,
        // and the deblocking filter between them, must match the decoder.
        let (w, h) = (128, 64);
        let base = test_picture(w, h, 3);
        let pictures: Vec<_> = (0..4u32)
            .map(|n| {
                let other = test_picture(w, h, 50 + n);
                let mix = |a: &[u8], b: &[u8], pw: usize| -> Vec<u8> {
                    a.iter()
                        .zip(b)
                        .enumerate()
                        .map(|(i, (&x, &y))| if i % pw < pw / 2 { x } else { y })
                        .collect()
                };
                let cw = w.div_ceil(2);
                (
                    mix(&base.0, &other.0, w),
                    mix(&base.1, &other.1, cw),
                    mix(&base.2, &other.2, cw),
                )
            })
            .collect();
        for qp in [22, 34] {
            let (stream, recons, sizes) = encode_sequence_stream(w, h, &pictures, qp);
            check_sequence(&stream, &recons);
            // Half of each P picture is a copy: noticeably smaller than the IDR picture.
            assert!(
                sizes[1..].iter().all(|&s| s < sizes[0] * 3 / 4),
                "qp {qp}: {sizes:?}"
            );
        }
    }

    #[test]
    fn moving_content_is_coded_with_motion_vectors() {
        // A larger scene moving 3 samples right and 2 down per picture.
        let (sw, sh) = (160, 120);
        let scene = test_picture(sw, sh, 21);
        let (w, h) = (128, 96);
        let window = |dx: usize, dy: usize| {
            let cut =
                |p: &[u8], pw: usize, x0: usize, y0: usize, ww: usize, hh: usize| -> Vec<u8> {
                    (0..hh)
                        .flat_map(|y| p[(y0 + y) * pw + x0..][..ww].to_vec())
                        .collect()
                };
            let (cw, chh, scw) = (w / 2, h / 2, sw / 2);
            (
                cut(&scene.0, sw, dx, dy, w, h),
                cut(&scene.1, scw, dx / 2, dy / 2, cw, chh),
                cut(&scene.2, scw, dx / 2, dy / 2, cw, chh),
            )
        };
        // Even steps keep the chroma aligned with the luma.
        let pictures: Vec<_> = (0..4).map(|n| window(20 - 4 * n, 16 - 2 * n)).collect();
        let (stream, recons, sizes) = encode_sequence_stream(w, h, &pictures, 30);
        if let Ok(path) = std::env::var("HEIFER_DUMP_P") {
            std::fs::write(path, &stream).unwrap();
        }
        check_sequence(&stream, &recons);
        eprintln!("slice sizes: {sizes:?}");
        assert!(sizes[1..].iter().all(|&s| s * 3 < sizes[0]), "{sizes:?}");
    }

    #[test]
    fn inter_blocks_code_a_residual() {
        // A scene moving 4 samples right and 2 down per picture, and getting brighter: the
        // motion predicts it well, but not exactly.
        let (sw, sh) = (160, 120);
        let scene = test_picture(sw, sh, 33);
        let (w, h) = (128, 96);
        let frame = |n: usize| {
            let (dx, dy) = (20 - 4 * n, 16 - 2 * n);
            let gain = 6 * n as i32;
            let cut = |p: &[u8],
                       pw: usize,
                       x0: usize,
                       y0: usize,
                       ww: usize,
                       hh: usize,
                       add: i32|
             -> Vec<u8> {
                (0..hh)
                    .flat_map(|y| {
                        p[(y0 + y) * pw + x0..][..ww]
                            .iter()
                            .map(|&v| (i32::from(v) + add).clamp(0, 255) as u8)
                            .collect::<Vec<_>>()
                    })
                    .collect()
            };
            (
                cut(&scene.0, sw, dx, dy, w, h, gain),
                cut(&scene.1, sw / 2, dx / 2, dy / 2, w / 2, h / 2, 0),
                cut(&scene.2, sw / 2, dx / 2, dy / 2, w / 2, h / 2, 0),
            )
        };
        let pictures: Vec<_> = (0..4).map(frame).collect();
        let (stream, recons, sizes) = encode_sequence_stream(w, h, &pictures, 30);
        if let Ok(path) = std::env::var("HEIFER_DUMP_P") {
            std::fs::write(path, &stream).unwrap();
        }
        check_sequence(&stream, &recons);
        eprintln!("slice sizes: {sizes:?}");
        assert!(sizes[1..].iter().all(|&s| s * 2 < sizes[0]), "{sizes:?}");
        // The brightness drift is corrected on a merge prediction (a good candidate plus a
        // residual) rather than by a new motion vector: without merge-with-residual the P
        // pictures total about 1070 bytes, more than this bound (0.36 × the IDR picture).
        let inter: usize = sizes[1..].iter().sum();
        assert!(inter * 100 < sizes[0] * 36, "{sizes:?}");
    }

    #[test]
    fn partitioned_inter_blocks_two_halves_move_apart() {
        // Two smooth bands moving in opposite directions, with the boundary inside the coding
        // units: each unit is then best predicted as two halves with a vector each, stacked
        // (2N×N) or side by side (N×2N), which a single 2N×2N vector cannot do and which
        // splitting into smaller units pays more syntax for.
        let split = 24usize;
        let margin = 32usize;
        let scene = |x: usize, y: usize| -> u8 {
            let fx = (x as f64) * std::f64::consts::TAU / 40.0;
            let fy = (y as f64) * std::f64::consts::TAU / 64.0;
            (128.0 + 60.0 * fx.sin() + 30.0 * fy.sin())
                .round()
                .clamp(0.0, 255.0) as u8
        };
        // `along` is the axis the bands move along, `across` the one the boundary crosses. The
        // frame is the longer one across, so as many units straddle the boundary either way.
        for vertical in [false, true] {
            let (w, h) = if vertical { (64, 128) } else { (128, 64) };
            let frame = |n: usize| {
                let shift = 4 * n;
                let moved = |x: usize, y: usize| -> u8 {
                    let (across, along) = if vertical { (x, y) } else { (y, x) };
                    let d = if across < split {
                        margin + shift
                    } else {
                        margin - shift
                    };
                    if vertical {
                        scene(along, across + d)
                    } else {
                        scene(along + d, across)
                    }
                };
                let luma: Vec<u8> = (0..h)
                    .flat_map(|y| (0..w).map(move |x| moved(x, y)).collect::<Vec<_>>())
                    .collect();
                let (cw, ch) = (w / 2, h / 2);
                let chroma = |off: f64| -> Vec<u8> {
                    (0..ch)
                        .flat_map(|y| {
                            (0..cw)
                                .map(move |x| {
                                    let (across, along) = if vertical { (x, y) } else { (y, x) };
                                    let d = if across < split / 2 {
                                        margin + shift
                                    } else {
                                        margin - shift
                                    };
                                    let v = if vertical {
                                        scene(2 * along, 2 * across + d)
                                    } else {
                                        scene(2 * along + d, 2 * across)
                                    };
                                    (f64::from(v) + off).round().clamp(0.0, 255.0) as u8
                                })
                                .collect::<Vec<_>>()
                        })
                        .collect()
                };
                (luma, chroma(-4.0), chroma(4.0))
            };
            let pictures: Vec<_> = (0..4).map(frame).collect();
            let (stream, recons, sizes) = encode_sequence_stream(w, h, &pictures, 32);
            check_sequence(&stream, &recons);
            // The halves keep moving apart, and the first two follow-ups are where a partition
            // pays: two prediction blocks in one unit, against a quadtree split into four with
            // their own headers (they cost about 212 (stacked) and 161 (side by side) bytes
            // here without partitions, against this bound of the intra picture's half).
            assert!(
                sizes[1] + sizes[2] < sizes[0] / 2,
                "vertical {vertical}: {sizes:?}"
            );
        }
    }

    #[test]
    fn asymmetric_inter_partition_follows_a_quarter() {
        // A 12-row band moves differently from the rest, over a fine texture so that a wrong
        // vector costs a real residual. That boundary is a quarter of a 16×16 coding unit, so
        // inside such a unit an asymmetric partition (AMP) predicts the band with its own
        // vector and the rest with another, under one set of headers, where a symmetric split
        // at the middle would not fit and splitting further pays for more headers.
        let (w, h) = (64usize, 64usize);
        let band = 12usize;
        let margin = 32usize;
        let texture = |x: usize, y: usize| -> u8 {
            let v = (x as u32)
                .wrapping_mul(2_654_435_761)
                .wrapping_add((y as u32).wrapping_mul(40_503));
            let v = v ^ (v >> 13) ^ (v >> 23);
            (v >> 7) as u8
        };
        let frame = |n: usize| {
            let shift = 8 * n;
            let moved = |x: usize, y: usize| -> u8 {
                let d = if y < band {
                    margin + shift
                } else {
                    margin - shift
                };
                texture(x + d, y)
            };
            let luma: Vec<u8> = (0..h)
                .flat_map(|y| (0..w).map(move |x| moved(x, y)).collect::<Vec<_>>())
                .collect();
            let (cw, ch) = (w / 2, h / 2);
            let chroma = |off: f64| -> Vec<u8> {
                (0..ch)
                    .flat_map(|y| {
                        (0..cw)
                            .map(move |x| {
                                let d = if y < band / 2 {
                                    margin + shift
                                } else {
                                    margin - shift
                                };
                                let v = f64::from(texture(2 * x + d, 2 * y)) + off;
                                v.round().clamp(0.0, 255.0) as u8
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect()
            };
            (luma, chroma(-4.0), chroma(4.0))
        };
        let pictures: Vec<_> = (0..4).map(frame).collect();
        let (stream, recons, sizes) = encode_sequence_stream(w, h, &pictures, 32);
        check_sequence(&stream, &recons);
        // The asymmetric partitions carry most of the gain here: the texture makes a wrong
        // vector expensive, and the 12-row band is a quarter of a 16×16 unit, so the encoder
        // codes it as 2N×nD with two vectors. The three predicted pictures total about 1469
        // bytes against this bound (two thirds of the intra picture); with only the symmetric
        // partitions they total about 2131.
        let inter: usize = sizes[1..].iter().sum();
        assert!(inter * 3 < sizes[0] * 2, "{sizes:?}");
    }

    #[test]
    fn sub_sample_motion_is_found() {
        // A smooth scene moving 1.25 samples right and 0.5 down per picture.
        let (w, h) = (128, 96);
        let value = |x: f64, y: f64, k: f64| -> u8 {
            (128.0
                + 50.0 * (x * 0.23 + k).sin()
                + 40.0 * (y * 0.19 - k).cos()
                + 20.0 * ((x + y) * 0.41).sin())
            .round()
            .clamp(0.0, 255.0) as u8
        };
        let frame = |n: usize| {
            let (ox, oy) = (1.25 * n as f64, 0.5 * n as f64);
            let luma: Vec<u8> = (0..w * h)
                .map(|i| value((i % w) as f64 - ox, (i / w) as f64 - oy, 0.0))
                .collect();
            let chroma = |k: f64| -> Vec<u8> {
                (0..(w / 2) * (h / 2))
                    .map(|i| {
                        value(
                            2.0 * (i % (w / 2)) as f64 - ox,
                            2.0 * (i / (w / 2)) as f64 - oy,
                            k,
                        )
                    })
                    .collect()
            };
            (luma, chroma(1.0), chroma(2.0))
        };
        let pictures: Vec<_> = (0..4).map(frame).collect();
        let (stream, recons, sizes) = encode_sequence_stream(w, h, &pictures, 30);
        if let Ok(path) = std::env::var("HEIFER_DUMP_P") {
            std::fs::write(path, &stream).unwrap();
        }
        check_sequence(&stream, &recons);
        eprintln!("slice sizes: {sizes:?}");
        assert!(sizes[1..].iter().all(|&s| s * 4 < sizes[0]), "{sizes:?}");
    }

    #[test]
    fn b_pictures_decode_as_the_encoder_reconstructs_them() {
        let (w, h) = (64usize, 48usize);
        let cw = w / 2;
        let ch = h / 2;
        let pictures: Vec<_> = (0..7)
            .map(|n| {
                let luma: Vec<u16> = (0..h)
                    .flat_map(|y| {
                        (0..w).map(move |x| {
                            let dx = x as f64 - 20.0 - 2.0 * n as f64;
                            let dy = y as f64 - 16.0 - 1.0 * n as f64;
                            (128.0 + 90.0 * (-(dx * dx + dy * dy) / 60.0).exp())
                                .round()
                                .clamp(0.0, 255.0) as u16
                        })
                    })
                    .collect();
                let cb = vec![120u16; cw * ch];
                let cr = vec![136u16; cw * ch];
                (luma, cb, cr)
            })
            .collect();
        let mut enc = SequenceEncoder::new(
            w as u32,
            h as u32,
            CodingOptions::default(),
            EncoderConfig {
                qp: 26,
                ..EncoderConfig::default()
            },
            30,
        )
        .with_b_frames(2);
        let mut encoded = Vec::new();
        for (luma, cb, cr) in &pictures {
            let planes = Planes16 {
                y: luma,
                chroma: Some((cb, cr)),
                bit_depth: 8,
            };
            encoded.extend(enc.push(planes).unwrap());
        }
        encoded.extend(enc.flush().unwrap());
        assert_eq!(encoded.len(), pictures.len());
        let display_order: Vec<usize> = encoded.iter().map(|f| f.display_index).collect();
        assert_eq!(display_order, vec![0, 3, 1, 2, 6, 4, 5]);
        assert!(encoded[0].keyframe);
        assert!(encoded[1..].iter().all(|f| !f.keyframe));

        let mut dec =
            heifer_hevc_dec::SequenceDecoder::new(DecodeOptions::new().with_verify_hash(true));
        let mut decoded_frames = Vec::new();
        let mut nal_types = Vec::new();
        for frame_out in &encoded {
            for slice in &frame_out.picture.slices {
                let nal = heifer_hevc_dec::nal::NalUnit::parse(slice).unwrap();
                nal_types.push(nal.header.unit_type);
            }
            decoded_frames.extend(
                dec.decode_in_display_order(&frame_out.picture.annex_b())
                    .unwrap(),
            );
        }
        decoded_frames.extend(dec.flush());
        assert_eq!(decoded_frames.len(), pictures.len());
        assert_eq!(
            nal_types,
            vec![
                heifer_hevc_dec::nal::NalUnitType::IrapSlice(19),
                heifer_hevc_dec::nal::NalUnitType::OtherSlice(1),
                heifer_hevc_dec::nal::NalUnitType::OtherSlice(0),
                heifer_hevc_dec::nal::NalUnitType::OtherSlice(0),
                heifer_hevc_dec::nal::NalUnitType::OtherSlice(1),
                heifer_hevc_dec::nal::NalUnitType::OtherSlice(0),
                heifer_hevc_dec::nal::NalUnitType::OtherSlice(0),
            ]
        );
        for (i, (frame, (src_y, src_cb, src_cr))) in
            decoded_frames.iter().zip(&pictures).enumerate()
        {
            let dec_y = crop(frame, 0, w, h);
            let mse = dec_y
                .iter()
                .zip(src_y)
                .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
                .sum::<f64>()
                / (w * h) as f64;
            let psnr = 10.0 * (255.0_f64.powi(2) / mse.max(1e-9)).log10();
            assert!(psnr > 34.0, "frame {i} luma PSNR too low: {psnr:.2} dB");
            assert_eq!(crop(frame, 1, cw, ch).len(), src_cb.len());
            assert_eq!(crop(frame, 2, cw, ch).len(), src_cr.len());
        }
    }

    #[test]
    fn b_pictures_bi_prediction_beats_p_on_cross_fade() {
        // Middle frame is the average of two distinct textured frames: bi-prediction (L0+L1)
        // predicts it nearly exactly with zero residual, whereas a single P reference cannot.
        let (w, h) = (64usize, 64usize);
        let cw = w / 2;
        let ch = h / 2;
        let tex_a: Vec<u16> = (0..h)
            .flat_map(|y| {
                (0..w).map(move |x| {
                    if ((x / 8) + (y / 8)) % 2 == 0 {
                        40
                    } else {
                        200
                    }
                })
            })
            .collect();
        let tex_b: Vec<u16> = (0..h)
            .flat_map(|_y| (0..w).map(move |x| if (x / 8) % 2 == 0 { 50 } else { 210 }))
            .collect();
        let blend: Vec<u16> = tex_a
            .iter()
            .zip(&tex_b)
            .map(|(&a, &b)| (a + b) / 2)
            .collect();
        let uv = vec![128u16; cw * ch];
        let cfg = EncoderConfig {
            qp: 28,
            ..EncoderConfig::default()
        };
        let encode_seq = |b_frames: usize| -> Vec<EncodedSequenceFrame> {
            let mut enc =
                SequenceEncoder::new(w as u32, h as u32, CodingOptions::default(), cfg, 10)
                    .with_b_frames(b_frames);
            let mut out = Vec::new();
            for y in [&tex_a, &blend, &tex_b] {
                let planes = Planes16 {
                    y,
                    chroma: Some((&uv, &uv)),
                    bit_depth: 8,
                };
                out.extend(enc.push(planes).unwrap());
            }
            out.extend(enc.flush().unwrap());
            out
        };
        let p_only = encode_seq(0);
        let with_b = encode_seq(1);
        let b_mid_bytes: usize = with_b[2].picture.slices.iter().map(Vec::len).sum();
        let p_mid_bytes: usize = p_only[1].picture.slices.iter().map(Vec::len).sum();
        assert!(
            b_mid_bytes * 2 < p_mid_bytes,
            "expected B mid frame ({b_mid_bytes} B) < half of P mid frame ({p_mid_bytes} B)"
        );
    }

    #[test]
    fn tmvp_qp_offsets_and_hierarchical_b_frames_decode() {
        // 5 frames with `b_frames = 3` form a dyadic mini-GOP: I0, P4 (+1 QP, TrailR),
        // B2 (+2 QP, TrailR ref), B1 (+3 QP, TrailN), B3 (+3 QP, TrailN), with TMVP enabled.
        let (w, h) = (64usize, 48usize);
        let cw = w / 2;
        let ch = h / 2;
        let pictures: Vec<_> = (0..5)
            .map(|n| {
                let luma: Vec<u16> = (0..h)
                    .flat_map(|y| {
                        (0..w).map(move |x| {
                            let dx = x as f64 - 16.0 - 2.0 * n as f64;
                            let dy = y as f64 - 14.0 - 1.0 * n as f64;
                            (128.0 + 95.0 * (-(dx * dx + dy * dy) / 50.0).exp())
                                .round()
                                .clamp(0.0, 255.0) as u16
                        })
                    })
                    .collect();
                let cb = vec![120u16; cw * ch];
                let cr = vec![136u16; cw * ch];
                (luma, cb, cr)
            })
            .collect();
        let mut enc = SequenceEncoder::new(
            w as u32,
            h as u32,
            CodingOptions::default(),
            EncoderConfig {
                qp: 24,
                ..EncoderConfig::default()
            },
            30,
        )
        .with_b_frames(3);
        let mut encoded = Vec::new();
        for (luma, cb, cr) in &pictures {
            encoded.extend(
                enc.push(Planes16 {
                    y: luma,
                    chroma: Some((cb, cr)),
                    bit_depth: 8,
                })
                .unwrap(),
            );
        }
        encoded.extend(enc.flush().unwrap());
        let display_order: Vec<usize> = encoded.iter().map(|f| f.display_index).collect();
        assert_eq!(display_order, vec![0, 4, 2, 1, 3]);

        let mut sets = heifer_hevc_dec::params::ParameterSets::default();
        for nal in &encoded[0].picture.parameter_sets {
            sets.add(&heifer_hevc_dec::nal::NalUnit::parse(nal).unwrap())
                .unwrap();
        }
        let mut nal_types = Vec::new();
        let mut qp_deltas = Vec::new();
        let mut tmvp_flags = Vec::new();
        for f in &encoded {
            let nal = heifer_hevc_dec::nal::NalUnit::parse(&f.picture.slices[0]).unwrap();
            let hdr =
                heifer_hevc_dec::slice::SliceHeader::parse(&nal.rbsp, &nal.header, &sets, None)
                    .unwrap();
            nal_types.push(nal.header.unit_type);
            qp_deltas.push(hdr.slice_qp_delta);
            tmvp_flags.push(hdr.slice_temporal_mvp_enabled_flag);
        }
        assert_eq!(
            nal_types,
            vec![
                heifer_hevc_dec::nal::NalUnitType::IrapSlice(19),
                heifer_hevc_dec::nal::NalUnitType::OtherSlice(1),
                heifer_hevc_dec::nal::NalUnitType::OtherSlice(1),
                heifer_hevc_dec::nal::NalUnitType::OtherSlice(0),
                heifer_hevc_dec::nal::NalUnitType::OtherSlice(0),
            ]
        );
        assert_eq!(qp_deltas, vec![0, 1, 2, 3, 3]);
        assert_eq!(tmvp_flags, vec![false, true, true, true, true]);

        let mut dec =
            heifer_hevc_dec::SequenceDecoder::new(DecodeOptions::new().with_verify_hash(true));
        let mut decoded = Vec::new();
        for f in &encoded {
            decoded.extend(dec.decode_in_display_order(&f.picture.annex_b()).unwrap());
        }
        decoded.extend(dec.flush());
        assert_eq!(decoded.len(), pictures.len());
    }

    #[test]
    fn b_frames_are_capped_and_bit_depth_is_fixed_within_a_gop() {
        let enc = |b| {
            SequenceEncoder::new(
                16,
                16,
                CodingOptions {
                    chroma_format: ChromaFormat::Monochrome,
                    lossless: false,
                },
                EncoderConfig::default(),
                30,
            )
            .with_b_frames(b)
        };
        assert_eq!(enc(1000).b_frames, 127);
        let (y8, y10) = (vec![100u16; 256], vec![400u16; 256]);
        let planes = |y, bit_depth| Planes16 {
            y,
            chroma: None,
            bit_depth,
        };
        for b in [0, 2] {
            let mut e = enc(b);
            e.push(planes(&y8, 8)).unwrap();
            assert!(
                matches!(e.push(planes(&y10, 10)), Err(Error::InvalidInput(_))),
                "b_frames {b}"
            );
        }
        let mut e = enc(0);
        e.encode(planes(&y8, 8)).unwrap();
        assert!(matches!(
            e.encode(planes(&y10, 10)),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn lossless_inter_sequence_is_exact_and_uses_skip() {
        let (w, h) = (32usize, 32usize);
        let [g, b, r] = test_picture_444(w, h, 7, 10);
        // Repeat the identical frame 4 times: P and B frames reproduce it 100% losslessly via skip.
        let mut enc = SequenceEncoder::new(
            w as u32,
            h as u32,
            CodingOptions {
                chroma_format: ChromaFormat::Chroma444,
                lossless: true,
            },
            EncoderConfig::default(),
            30,
        )
        .with_b_frames(2);
        let mut encoded = Vec::new();
        for _ in 0..4 {
            encoded.extend(
                enc.push(Planes16 {
                    y: &g,
                    chroma: Some((&b, &r)),
                    bit_depth: 10,
                })
                .unwrap(),
            );
        }
        encoded.extend(enc.flush().unwrap());
        assert_eq!(encoded.len(), 4);
        // P and B frames on identical 10-bit 4:4:4 frames skip completely and stay tiny.
        let idr_bytes = encoded[0].picture.slices[0].len();
        for f in &encoded[1..] {
            assert!(
                f.picture.slices[0].len() * 10 < idr_bytes,
                "expected tiny inter lossless slice ({} vs IDR {idr_bytes})",
                f.picture.slices[0].len()
            );
        }
        let mut dec =
            heifer_hevc_dec::SequenceDecoder::new(DecodeOptions::new().with_verify_hash(true));
        let mut decoded = Vec::new();
        for f in &encoded {
            decoded.extend(dec.decode_in_display_order(&f.picture.annex_b()).unwrap());
        }
        decoded.extend(dec.flush());
        assert_eq!(decoded.len(), 4);
        for frame in &decoded {
            assert_eq!(crop(frame, 0, w, h), g);
            assert_eq!(crop(frame, 1, w, h), b);
            assert_eq!(crop(frame, 2, w, h), r);
        }
    }

    #[test]
    fn speed_presets_produce_decodable_b_frame_sequences() {
        let (w, h) = (64usize, 48usize);
        let pictures: Vec<_> = (0..4)
            .map(|n| {
                let luma: Vec<u16> = (0..w * h)
                    .map(|i| (((i % w) + (i / w) + n * 4) * 3 % 255) as u16)
                    .collect();
                let uv = vec![128u16; (w / 2) * (h / 2)];
                (luma, uv)
            })
            .collect();
        for speed in [SpeedPreset::Fast, SpeedPreset::Medium, SpeedPreset::Slow] {
            let mut enc = SequenceEncoder::new(
                w as u32,
                h as u32,
                CodingOptions::default(),
                EncoderConfig {
                    qp: 28,
                    speed,
                    ..EncoderConfig::default()
                },
                30,
            )
            .with_b_frames(2);
            let mut encoded = Vec::new();
            for (y, uv) in &pictures {
                encoded.extend(
                    enc.push(Planes16 {
                        y,
                        chroma: Some((uv, uv)),
                        bit_depth: 8,
                    })
                    .unwrap(),
                );
            }
            encoded.extend(enc.flush().unwrap());
            let mut dec =
                heifer_hevc_dec::SequenceDecoder::new(DecodeOptions::new().with_verify_hash(true));
            let mut decoded = Vec::new();
            for f in &encoded {
                decoded.extend(dec.decode_in_display_order(&f.picture.annex_b()).unwrap());
            }
            decoded.extend(dec.flush());
            assert_eq!(decoded.len(), pictures.len());
        }
    }

    /// What the engine of Fastest leaves out is coded as Fast does.
    #[test]
    fn fastest_is_fast_in_422() {
        let (w, h) = (96usize, 72usize);
        let luma: Vec<u16> = (0..w * h).map(|i| (i * i / 7 % 251) as u16).collect();
        let chroma: Vec<u16> = (0..w / 2 * h).map(|i| (i * 5 % 199) as u16).collect();
        let planes = Planes16 {
            y: &luma,
            chroma: Some((&chroma, &chroma)),
            bit_depth: 8,
        };
        let options = CodingOptions::new(ChromaFormat::Chroma422, false);
        let encode = |speed| {
            let config = EncoderConfig::default().with_speed(speed);
            let picture = encode_picture16_with(w as u32, h as u32, planes, &options, &config);
            picture.unwrap().annex_b()
        };
        assert!(encode(SpeedPreset::Fastest) == encode(SpeedPreset::Fast));
    }

    /// Coding the rows of CTUs on several threads gives the bytes of the sequential encoder,
    /// whatever the scheduling: in 4:2:0, in monochrome (with a sawtooth like the alpha planes
    /// of the gate), in a picture one CTU wide, and when the last row and column are partial.
    #[test]
    fn wavefront_threads_give_same_stream() {
        for (w, h, mono) in [
            (256, 256, true),
            (320, 200, false),
            (64, 200, false),
            (200, 136, true),
        ] {
            let (y, cb, cr) = test_picture(w, h, (w + h) as u32);
            let saw: Vec<u16> = (0..w * h)
                .map(|i| ((i % w + i / w) as u16 * 3) & 255)
                .collect();
            let y16: Vec<u16> = y.iter().map(|&v| u16::from(v)).collect();
            let (cb16, cr16): (Vec<u16>, Vec<u16>) = (
                cb.iter().map(|&v| u16::from(v)).collect(),
                cr.iter().map(|&v| u16::from(v)).collect(),
            );
            let planes = Planes16 {
                y: if mono { &saw } else { &y16 },
                chroma: (!mono).then_some((&cb16[..], &cr16[..])),
                bit_depth: 8,
            };
            let format = if mono {
                ChromaFormat::Monochrome
            } else {
                ChromaFormat::Chroma420
            };
            let options = CodingOptions::new(format, false);
            let encode = |threads| {
                let config = EncoderConfig::default().with_qp(30).with_threads(threads);
                encode_picture16_with(w as u32, h as u32, planes, &options, &config)
                    .unwrap()
                    .annex_b()
            };
            let one = encode(1);
            for threads in [2, 4] {
                assert!(
                    encode(threads) == one,
                    "{w}x{h} mono {mono}, {threads} threads"
                );
            }
            // Threads that join while the picture is coded.
            let spare = SpareThreads::default();
            spare.give(3);
            let config = EncoderConfig::default().with_qp(30);
            let (w, h) = (w as u32, h as u32);
            let shared = encode_picture16_sharing(w, h, planes, &options, &config, Some(&spare));
            assert!(shared.unwrap().annex_b() == one, "{w}x{h} mono {mono}");
            assert_eq!(spare.take(4), 3, "every thread is given back");
        }
    }
}
