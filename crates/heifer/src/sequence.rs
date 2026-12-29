//! Image sequences (`.heics`, bursts, animations): pictures stored as the samples of a track.
//!
//! [`read_sequence`] describes the main sequence track: picture size, frame timing and which
//! frames are keyframes. [`decode_sequence`] decodes every frame in display order, and
//! [`decode_sequence_frame`] one frame, decoding from the keyframe before it.
//!
//! Frames are numbered in display order. With B frames, a file stores them in another
//! (decoding) order, given by the composition offsets of the track (`ctts`).
//!
//! Auxiliary `auxl` alpha tracks are composited automatically when present. Multi-layer HEVC
//! tracks without an `auxl` track (such as Apple `hevc_alpha.mov` or MV-HEVC videos) currently
//! decode their base layer opaque through this facade; full multi-view decoding of MV-HEVC
//! streams is exposed by `heifer_hevc_dec`.

use crate::control::ControlExt as _;
#[cfg(not(feature = "heic"))]
use crate::hevc::decode_error;
use crate::hevc::{DecodeOptions, SequenceDecoder};
use heifer_isobmff::track::{Track, parse_tracks};
use heifer_isobmff::{FourCC, hevc_annex_b};

use crate::color::{ColorParams, NativeFrame, effective_rgb_depth, frame_view_to_rgba_sized};
#[cfg(feature = "png")]
use crate::png;
#[cfg(feature = "webp")]
use crate::webp;
use crate::{DecodeControl, Error, Image, Options, format};

/// One frame of a sequence.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct FrameInfo {
    /// How long the frame is shown, in seconds.
    pub duration: f64,
    /// Whether the frame decodes on its own (a sync sample). For WebP and PNG, whether it is the first
    /// one or replaces the whole canvas.
    pub keyframe: bool,
}

/// The main image sequence of a file.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SequenceInfo {
    /// Track ID of the sequence; 0 for WebP and PNG, which have no tracks.
    pub track_id: u32,
    /// Picture width.
    pub width: u32,
    /// Picture height.
    pub height: u32,
    /// The frames, in display order.
    pub frames: Vec<FrameInfo>,
    /// How long to wait before the first frame, in seconds (empty edits of the edit list).
    pub start_delay: f64,
    /// Whether the frames play again forever (the edit list's repeat flag with an indefinite
    /// duration). A finite number of repeats is already in [`frames`](Self::frames), except for
    /// WebP: see [`loop_count`](Self::loop_count).
    pub repeats_forever: bool,
    /// How many times to play the [`frames`](Self::frames), `0` for ever, as
    /// `EncodeOptions::loop_count` takes it. Only WebP and PNG give other values than 0
    /// and 1.
    pub loop_count: u16,
}

impl SequenceInfo {
    /// Total duration of the frames, in seconds, without the
    /// [`start_delay`](Self::start_delay).
    pub fn duration(&self) -> f64 {
        self.frames.iter().map(|f| f.duration).sum()
    }
}

/// The main track: the first picture or video track that is not a thumbnail or auxiliary
/// track of another one.
pub(crate) fn main_track(bytes: &[u8]) -> Result<Option<Track>, Error> {
    format::refuse(bytes)?;
    Ok(parse_tracks(bytes)?.into_iter().find(|t| {
        matches!(&t.handler.0, b"pict" | b"vide")
            && !t
                .references
                .iter()
                .any(|(kind, _)| matches!(&kind.0, b"thmb" | b"auxl"))
    }))
}

/// The alpha auxiliary track of `main`, if any (`tref` `auxl`, matching sample count).
pub(crate) fn alpha_track(bytes: &[u8], main: &Track) -> Result<Option<Track>, Error> {
    Ok(parse_tracks(bytes)?.into_iter().find(|t| {
        t.id != main.id
            && (t.hevc_config.is_some() || t.av1_config.is_some())
            && t.samples.len() == main.samples.len()
            && t.auxiliary_type.as_deref().is_none_or(crate::is_alpha_urn)
            && t.references
                .iter()
                .any(|(kind, ids)| kind.0 == *b"auxl" && ids.contains(&main.id))
    }))
}

/// Compact summary of the main image sequence track, read without decoding frames.
pub(crate) struct SequenceSummary {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub has_alpha: bool,
    pub coding: FourCC,
}

/// Whether `bytes` contains a main image/video sequence track.
pub(crate) fn has_sequence_track(bytes: &[u8]) -> bool {
    main_track(bytes).ok().flatten().is_some()
}

/// Returns [`SequenceSummary`] for the main sequence track of `bytes`, if one exists. `read` gives
/// the bytes at an offset of the file.
pub(crate) fn sequence_summary(
    bytes: &[u8],
    read: impl FnOnce(u64, usize) -> Option<Vec<u8>>,
) -> Result<Option<SequenceSummary>, Error> {
    #[cfg(not(feature = "avif"))]
    let _ = read;
    let Some(track) = main_track(bytes)? else {
        return Ok(None);
    };
    // As `frame_image` does, the matrix is that of the bitstream.
    let (bit_depth, matrix) = match &track.coding.0 {
        b"hvc1" | b"hev1" => match &track.hevc_config {
            Some(config) => crate::hevc_coding(config)?,
            None => (8, 2),
        },
        #[cfg(feature = "avif")]
        b"av01" => match &track.av1_config {
            Some(config) => {
                let (bit_depth, matrix) = crate::av1_coding(config)?;
                // `av1C` may go without the sequence header, which the first sample then has.
                let matrix = matrix.or_else(|| {
                    let sample = track.samples.first()?;
                    let head = read(sample.offset, crate::AV1_HEAD.min(sample.size as usize))?;
                    Some(crate::av1::sequence_info(&head).ok()??.3)
                });
                (bit_depth, matrix.unwrap_or(2))
            }
            None => (8, 2),
        },
        _ => {
            return Err(Error::Unsupported(format!(
                "sequence track coding `{}`",
                track.coding
            )));
        }
    };
    let has_alpha = alpha_track(bytes, &track)?.is_some();
    Ok(Some(SequenceSummary {
        width: track.width,
        height: track.height,
        bit_depth: effective_rgb_depth(bit_depth, matrix),
        has_alpha,
        coding: track.coding,
    }))
}

/// The main image sequence of a HEIF file, or `None` if it has none. With the `webp` feature,
/// also the animation of a WebP file, and with `png`, of a PNG file. TIFF files have none.
pub fn read_sequence(bytes: &[u8]) -> Result<Option<SequenceInfo>, Error> {
    #[cfg(feature = "webp")]
    if format::is_webp(bytes) {
        return webp::read_sequence(bytes);
    }
    #[cfg(feature = "tiff")]
    if format::is_tiff(bytes) {
        return Ok(None);
    }
    #[cfg(feature = "png")]
    if format::is_png(bytes) {
        return png::read_sequence(bytes);
    }
    let Some(track) = main_track(bytes)? else {
        return Ok(None);
    };
    let scale = f64::from(track.timescale.max(1));
    let frames = track
        .presentation()
        .into_iter()
        .map(|(i, ticks)| FrameInfo {
            duration: ticks as f64 / scale,
            keyframe: track.samples[i].sync,
        })
        .collect();
    Ok(Some(SequenceInfo {
        track_id: track.id,
        width: track.width,
        height: track.height,
        frames,
        start_delay: track.start_delay() as f64 / scale,
        repeats_forever: track.repeats_forever(),
        loop_count: u16::from(!track.repeats_forever()),
    }))
}

/// Decodes every frame of the main sequence, in display order.
///
/// When the sequence is made of closed groups of pictures (no RASL picture), several groups are
/// decoded at once, on up to [`Options::max_threads`] threads. Their frames wait, as decoded
/// pictures, until the groups before them are shown: the number of groups decoded at once is
/// limited so that this stays under 1 GiB. The frames are the same as with one thread.
pub fn decode_sequence(bytes: &[u8]) -> Result<SequenceFrames<'_>, Error> {
    decode_sequence_with_options(bytes, &Options::default())
}

/// Like [`decode_sequence`], with decoding options.
pub fn decode_sequence_with_options<'a>(
    bytes: &'a [u8],
    options: &Options,
) -> Result<SequenceFrames<'a>, Error> {
    SequenceFrames::open(bytes, options, None)
}

/// Like [`decode_sequence_with_options`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_sequence_with_control<'a>(
    bytes: &'a [u8],
    options: &Options,
    control: &DecodeControl,
) -> Result<SequenceFrames<'a>, Error> {
    control.check()?;
    SequenceFrames::open(bytes, options, Some(control))
}

/// Like [`decode_sequence_with_options`], taking ownership of the file.
#[cfg(feature = "image")]
pub(crate) fn decode_sequence_owned(
    bytes: Vec<u8>,
    options: &Options,
) -> Result<SequenceFrames<'static>, Error> {
    SequenceFrames::open(bytes, options, None)
}

/// Decodes frame `index` (in display order) of the main sequence, from the keyframe before
/// it in decoding order.
pub fn decode_sequence_frame(bytes: &[u8], index: usize) -> Result<Image, Error> {
    decode_sequence_frame_with_options(bytes, index, &Options::default())
}

/// Like [`decode_sequence_frame`], with decoding options.
pub fn decode_sequence_frame_with_options(
    bytes: &[u8],
    index: usize,
    options: &Options,
) -> Result<Image, Error> {
    decode_sequence_frame_impl(bytes, index, options, None)
}

/// Like [`decode_sequence_frame_with_options`], with a [`DecodeControl`] for cancellation and
/// progress.
pub fn decode_sequence_frame_with_control(
    bytes: &[u8],
    index: usize,
    options: &Options,
    control: &DecodeControl,
) -> Result<Image, Error> {
    control.check()?;
    decode_sequence_frame_impl(bytes, index, options, Some(control.clone()))
}

fn decode_sequence_frame_impl(
    bytes: &[u8],
    index: usize,
    options: &Options,
    control: Option<DecodeControl>,
) -> Result<Image, Error> {
    #[cfg(feature = "webp")]
    if format::is_webp(bytes) {
        return webp::decode_frame(bytes, index, options, control.as_ref())?.ok_or(NO_SEQUENCE);
    }
    #[cfg(feature = "png")]
    if format::is_png(bytes) {
        return png::decode_frame(bytes, index, options, control.as_ref())?.ok_or(NO_SEQUENCE);
    }
    let track = main_track(bytes)?.ok_or(NO_SEQUENCE)?;
    let (sample, _) = *track
        .presentation()
        .get(index)
        .ok_or(Error::Invalid("frame index out of range"))?;
    let start = track.samples[..=sample]
        .iter()
        .rposition(|s| s.sync)
        .ok_or(Error::Invalid("no keyframe before the frame"))?;
    let mut frames = TrackFrames::new(bytes, track, start, options, control.clone())?;
    frames.last = sample;
    let total = sample - start + 1;
    for step in start..sample {
        frames.decode_next(false)?;
        if let Some(c) = &control {
            c.report(step - start + 1, total);
        }
    }
    let img = frames
        .decode_next(true)?
        .ok_or(Error::Invalid("frame index out of range"))?;
    if let Some(c) = &control {
        c.report(total, total);
    }
    Ok(img)
}

/// The groups of pictures of a track, as ranges of sample indices from one sync sample to the
/// next, when each can be decoded on its own: the track starts with a sync sample and holds no
/// RASL picture (NAL unit types 8 and 9), the only pictures after a sync sample that may refer
/// to the group before it. `None` otherwise, when a sample cannot be read, or when one changes
/// to larger pictures than the memory budget expects.
fn closed_gops(track: &Track, bytes: &[u8]) -> Option<Vec<std::ops::Range<usize>>> {
    if !track.samples.first()?.sync {
        return None;
    }
    let pixels = picture_pixels(track);
    if let Some(cfg) = &track.hevc_config {
        let len_size = usize::from(cfg.nal_length_size);
        if !(1..=4).contains(&len_size) {
            return None;
        }
        for index in 0..track.samples.len() {
            let mut data = track.sample_data(bytes, index).ok()?;
            let mut first_picture_type = None;
            while data.len() > len_size {
                let (len, rest) = data.split_at(len_size);
                let len = len
                    .iter()
                    .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
                let nal = rest.get(..len)?;
                let nal_type = nal.first().map(|b| (b >> 1) & 0x3f);
                if matches!(nal_type, Some(8 | 9)) {
                    return None;
                }
                if nal_type == Some(33)
                    && crate::sps_pixels(&[nal.to_vec()]).is_none_or(|found| found > pixels)
                {
                    return None;
                }
                if first_picture_type.is_none() && nal_type.is_some_and(|t| t < 32) {
                    first_picture_type = nal_type;
                }
                data = &rest[len..];
            }
            // A sync sample flagged by the container that is not a random access picture (types
            // 16 to 23) may depend on the samples before it: decoding it with a fresh decoder, as
            // a group thread does, could fail where the sequential decoder succeeds.
            if track.samples[index].sync
                && !first_picture_type.is_some_and(|t| (16..=23).contains(&t))
            {
                return None;
            }
        }
    } else {
        #[cfg(feature = "avif")]
        if let Some(cfg) = &track.av1_config {
            for index in 0..track.samples.len() {
                if !track.samples[index].sync {
                    continue;
                }
                let data = track.sample_data(bytes, index).ok()?;
                let frames = heifer_av1_dec::frames(data, &cfg.config_obus).ok()?;
                let first = frames.first()?;
                if first.header.frame_type != heifer_av1_dec::FrameType::Key
                    || first.header.show_existing_frame.is_some()
                    || u64::from(first.header.upscaled_width) * u64::from(first.header.frame_height)
                        > pixels
                {
                    return None;
                }
            }
        } else {
            return None;
        }
        #[cfg(not(feature = "avif"))]
        return None;
    }
    let starts: Vec<usize> = (0..track.samples.len())
        .filter(|&i| track.samples[i].sync)
        .collect();
    Some(
        starts
            .iter()
            .zip(starts.iter().skip(1).chain([&track.samples.len()]))
            .map(|(&a, &b)| a..b)
            .collect(),
    )
}

/// Pixels of a coded picture of a track. The parameter sets give its size: the track size is only
/// the display size, up to a block smaller, and may be 0 or a lie.
fn picture_pixels(track: &Track) -> u64 {
    let displayed = (u64::from(track.width) + 64) * (u64::from(track.height) + 64);
    let hevc = track
        .hevc_config
        .as_ref()
        .and_then(|c| crate::sps_pixels(&c.nal_units))
        .unwrap_or(0);
    #[cfg(feature = "avif")]
    let av1 = track
        .av1_config
        .as_ref()
        .and_then(|c| crate::av1::sequence_info(&c.config_obus).ok().flatten())
        .map(|(w, h, ..)| u64::from(w) * u64::from(h))
        .unwrap_or(0);
    #[cfg(not(feature = "avif"))]
    let av1 = 0;
    hevc.max(av1).max(displayed)
}

const NO_SEQUENCE: Error = Error::Invalid("file has no image sequence");

/// The frames of an image sequence, decoded one by one (see [`decode_sequence`]).
pub struct SequenceFrames<'a>(Frames<'a>);

enum Frames<'a> {
    Track(Box<TrackFrames<'a>>),
    #[cfg(feature = "webp")]
    WebP(webp::Frames),
    #[cfg(feature = "png")]
    Png(png::Frames<'a>),
}

impl<'a> SequenceFrames<'a> {
    fn open(
        bytes: impl Into<std::borrow::Cow<'a, [u8]>>,
        options: &Options,
        control: Option<&DecodeControl>,
    ) -> Result<Self, Error> {
        let bytes = bytes.into();
        #[cfg(feature = "webp")]
        if format::is_webp(&bytes) {
            let frames = webp::Frames::new(&bytes, options, control)?.ok_or(NO_SEQUENCE)?;
            return Ok(Self(Frames::WebP(frames)));
        }
        #[cfg(feature = "png")]
        if format::is_png(&bytes) {
            let frames = png::Frames::new(bytes, options, control)?.ok_or(NO_SEQUENCE)?;
            return Ok(Self(Frames::Png(frames)));
        }
        let track = main_track(&bytes)?.ok_or(NO_SEQUENCE)?;
        let frames = TrackFrames::new(bytes, track, 0, options, control.cloned())?;
        Ok(Self(Frames::Track(Box::new(frames))))
    }

    /// Number of frames of the sequence.
    pub fn len(&self) -> usize {
        match &self.0 {
            Frames::Track(frames) => frames.order.len(),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => frames.len(),
            #[cfg(feature = "png")]
            Frames::Png(frames) => frames.len(),
        }
    }

    /// Whether the sequence has no frame.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl std::fmt::Debug for SequenceFrames<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("SequenceFrames");
        match &self.0 {
            Frames::Track(frames) => debug
                .field("track_id", &frames.track.id)
                .field("next", &frames.next),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => debug.field("len", &frames.len()),
            #[cfg(feature = "png")]
            Frames::Png(frames) => debug.field("len", &frames.len()),
        };
        debug.finish_non_exhaustive()
    }
}

impl Iterator for SequenceFrames<'_> {
    type Item = Result<Image, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            Frames::Track(frames) => frames.next(),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => frames.next(),
            #[cfg(feature = "png")]
            Frames::Png(frames) => frames.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.0 {
            Frames::Track(frames) => frames.size_hint(),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => frames.size_hint(),
            #[cfg(feature = "png")]
            Frames::Png(frames) => frames.size_hint(),
        }
    }
}

/// The frames of a sequence track.
struct TrackFrames<'a> {
    /// The file: borrowed, or owned by the `image` crate integration.
    bytes: std::borrow::Cow<'a, [u8]>,
    track: Track,
    decoder: TrackDecoder,
    /// Auxiliary alpha track and its decoder, when the sequence has transparency.
    alpha: Option<(Track, TrackDecoder)>,
    /// Next sample to decode, in decoding order.
    next: usize,
    /// Last sample that may be decoded: none is decoded ahead after it.
    last: usize,
    /// Samples decoded so far, again after a rewind included.
    decoded: usize,
    /// Sample indices in presentation order (display order, edited by the edit list).
    order: Vec<usize>,
    /// Display rank of each sample, `usize::MAX` for samples that are not displayed.
    rank: Vec<usize>,
    /// Next frame to return, in display order.
    shown: usize,
    /// Decoded frames waiting for their turn: sample index and image.
    pending: Vec<(usize, Image)>,
    /// Pixels of the frames in `pending`.
    pending_pixels: u64,
    /// Groups of pictures decoded on other threads, when the sequence allows it.
    parallel: Option<Parallel>,
    /// `Options::max_pixels`, for the group-of-pictures threads.
    max_pixels: u64,
    /// `Options::threads()`, used on sequential decode & rewind.
    threads: usize,
    /// Cancellation and progress handle.
    control: Option<DecodeControl>,
}

/// Most memory, in bytes, for the decoded frames of the groups of pictures decoded ahead.
/// Frames wait as decoded pictures (16-bit planes: 3 bytes per pixel in 4:2:0), and a group
/// started is decoded to its end: the number of groups decoded at once follows from this
/// budget, e.g. five groups of 30 frames of 4:2:0 1080p.
const PARALLEL_BUDGET_BYTES: u64 = 1 << 30;

/// A frame sent back by a group-of-pictures thread: its sample index and decoded plane(s).
type DecodedFrame = (usize, Result<(NativeFrame, Option<NativeFrame>), Error>);

/// A frame in decoding order, with its sample index, converted to an image.
type Decoded = (usize, Result<Image, Error>);

/// Closed groups of pictures decoded on worker threads, each sending its frames back in
/// decoding order. At most `running_max` groups are decoded at once, so that their frames,
/// which wait until the groups before them are shown, stay within the memory budget.
struct Parallel {
    /// Groups not started yet, in decoding order.
    todo: std::collections::VecDeque<std::ops::Range<usize>>,
    /// Groups being decoded, in decoding order: the frames of the first one come next.
    running: std::collections::VecDeque<std::sync::mpsc::Receiver<DecodedFrame>>,
    running_max: usize,
    /// Threads of each group: more than one when there are fewer groups than threads.
    group_threads: usize,
}

#[derive(Clone)]
pub(crate) enum TrackConfig {
    Hevc(heifer_isobmff::boxes::HevcConfig),
    #[cfg(feature = "avif")]
    Av1(heifer_isobmff::boxes::Av1Config),
}

impl TrackConfig {
    pub(crate) fn from_track(track: &Track, kind: &str) -> Result<Self, Error> {
        if let Some(cfg) = &track.hevc_config {
            return Ok(Self::Hevc(cfg.clone()));
        }
        #[cfg(feature = "avif")]
        if let Some(cfg) = &track.av1_config {
            return Ok(Self::Av1(cfg.clone()));
        }
        Err(Error::Unsupported(format!(
            "{kind} coding `{}`",
            track.coding
        )))
    }
}

pub(crate) enum TrackDecoder {
    Hevc(Box<SequenceDecoder>),
    #[cfg(feature = "avif")]
    Av1(Box<crate::av1::SampleDecoder>),
}

/// What a group-of-pictures thread needs, owned: it outlives no borrow.
struct GroupJob {
    config: TrackConfig,
    /// The samples of the group, with the index of the first one.
    samples: Vec<Vec<u8>>,
    /// Auxiliary alpha track config and samples for the same group, if present.
    alpha: Option<(TrackConfig, Vec<Vec<u8>>)>,
    first: usize,
    max_pixels: u64,
    threads: usize,
    control: Option<DecodeControl>,
}

pub(crate) fn check_track_size(track: &Track, max_pixels: u64) -> Result<(), Error> {
    if max_pixels == 0 {
        return Err(Error::LimitExceeded("image exceeds size limit"));
    }
    if track.width > 0 && track.height > 0 {
        crate::check_size(track.width, track.height, max_pixels)?;
    }
    Ok(())
}

pub(crate) fn new_sequence_decoder(
    config: &TrackConfig,
    max_pixels: u64,
    threads: usize,
    control: Option<&DecodeControl>,
) -> Result<TrackDecoder, Error> {
    match config {
        TrackConfig::Hevc(cfg) => {
            let options = DecodeOptions::new()
                .with_max_pixels(max_pixels)
                .with_max_threads(threads);
            let mut decoder = SequenceDecoder::new(options);
            if let Some(control) = control {
                decoder.set_cancel(control.cancel_flag());
            }
            decoder.add_parameter_sets(&hevc_annex_b(cfg, &[])?)?;
            Ok(TrackDecoder::Hevc(Box::new(decoder)))
        }
        #[cfg(feature = "avif")]
        TrackConfig::Av1(cfg) => Ok(TrackDecoder::Av1(Box::new(crate::av1::SampleDecoder::new(
            &cfg.config_obus,
            max_pixels,
            threads,
        )?))),
    }
}

pub(crate) fn decode_sample_frame(
    config: &TrackConfig,
    decoder: &mut TrackDecoder,
    data: &[u8],
    index: usize,
    max_pixels: u64,
) -> Result<NativeFrame, Error> {
    decode_sample_frame_or_skip(config, decoder, data, index, max_pixels)?.ok_or(
        Error::Unsupported(
            "RASL picture after a random access point (its references are missing)".into(),
        ),
    )
}

pub(crate) fn decode_sample_frame_or_skip(
    config: &TrackConfig,
    decoder: &mut TrackDecoder,
    data: &[u8],
    index: usize,
    max_pixels: u64,
) -> Result<Option<NativeFrame>, Error> {
    match (config, decoder) {
        (TrackConfig::Hevc(cfg), TrackDecoder::Hevc(dec)) => {
            let _ = max_pixels;
            // Parameter sets come from hvcC: the sample holds the picture's NAL units only.
            let mut picture_config = cfg.clone();
            picture_config.nal_units.clear();
            let stream = hevc_annex_b(&picture_config, data)?;
            let frame = dec.decode_or_skip(&stream);
            let frame = frame.map_err(|e| decode_error(e, index))?;
            Ok(frame.map(NativeFrame::U16))
        }
        #[cfg(feature = "avif")]
        (TrackConfig::Av1(_), TrackDecoder::Av1(decoder)) => {
            Ok(Some(decoder.decode(data)?.ok_or(Error::Invalid(
                "AV1 sequence sample produced no shown frame",
            ))?))
        }
        #[cfg(feature = "avif")]
        _ => unreachable!("decoder kind always matches track config"),
    }
}

/// Decodes some of the next `samples` at once, when it is faster: decoding them one by one then
/// takes what is ready.
fn decode_samples_ahead<'a>(decoder: &mut TrackDecoder, samples: impl Iterator<Item = &'a [u8]>) {
    #[cfg(feature = "avif")]
    if let TrackDecoder::Av1(decoder) = decoder {
        decoder.decode_ahead(samples);
    }
    #[cfg(not(feature = "avif"))]
    let _ = (decoder, samples);
}

/// The samples of `track` from `index` to `last`, up to one that cannot be read.
fn samples<'a>(
    track: &'a Track,
    bytes: &'a [u8],
    index: usize,
    last: usize,
) -> impl Iterator<Item = &'a [u8]> {
    (index..=last).map_while(move |i| track.sample_data(bytes, i).ok())
}

impl GroupJob {
    /// Decodes the group from its sync sample, sending each frame in decoding order. Stops at
    /// the first error, or when the receiver is gone.
    fn run(self, tx: &std::sync::mpsc::Sender<DecodedFrame>) {
        let mut decoder = new_sequence_decoder(
            &self.config,
            self.max_pixels,
            self.threads,
            self.control.as_ref(),
        );
        let mut alpha_decoder = self.alpha.as_ref().map(|(cfg, _)| {
            new_sequence_decoder(cfg, self.max_pixels, self.threads, self.control.as_ref())
        });
        for (k, data) in self.samples.iter().enumerate() {
            if let Some(c) = &self.control
                && let Err(e) = c.check()
            {
                let _ = tx.send((self.first + k, Err(e)));
                return;
            }
            let index = self.first + k;
            let frame = match &mut decoder {
                Ok(dec) => {
                    decode_samples_ahead(dec, self.samples[k..].iter().map(Vec::as_slice));
                    decode_sample_frame(&self.config, dec, data, index, self.max_pixels)
                }
                Err(e) => Err(decode_setup_error(e)),
            };
            let alpha_frame = match (&frame, &self.alpha, &mut alpha_decoder) {
                (Ok(_), Some((cfg, samples)), Some(Ok(dec))) => {
                    decode_samples_ahead(dec, samples[k..].iter().map(Vec::as_slice));
                    match decode_sample_frame(cfg, dec, &samples[k], index, self.max_pixels) {
                        Ok(a) => Some(a),
                        Err(e) => {
                            let _ = tx.send((index, Err(e)));
                            return;
                        }
                    }
                }
                (Ok(_), Some(_), Some(Err(e))) => {
                    let _ = tx.send((index, Err(decode_setup_error(e))));
                    return;
                }
                _ => None,
            };
            let failed = frame.is_err();
            if tx.send((index, frame.map(|f| (f, alpha_frame)))).is_err() || failed {
                return;
            }
        }
    }
}

fn decode_setup_error(e: &Error) -> Error {
    match e {
        Error::Cancelled => Error::Cancelled,
        Error::Invalid(s) => Error::Invalid(s),
        Error::LimitExceeded(s) => Error::LimitExceeded(s),
        Error::Unsupported(s) => Error::Unsupported(s.clone()),
        other => Error::Unsupported(other.to_string()),
    }
}

impl Parallel {
    /// The decoded frames of the sequence in decoding order, from worker threads, or `None`
    /// when the sequence cannot be split or one thread would do.
    fn new(track: &Track, alpha: Option<&Track>, bytes: &[u8], options: &Options) -> Option<Self> {
        let threads = options.threads();
        let groups = closed_gops(track, bytes)?;
        if let Some(alpha) = alpha
            && closed_gops(alpha, bytes).as_ref() != Some(&groups)
        {
            return None;
        }
        let longest = groups.iter().map(|g| g.len()).max().unwrap_or(1) as u64;
        // 16-bit samples: a luma plane and two chroma planes, a quarter, half or full size.
        let picture_bytes = |track: &Track| {
            let chroma_quarters = if let Some(c) = &track.hevc_config {
                match c.chroma_format {
                    0 => 0,
                    1 => 2,
                    2 => 4,
                    _ => 8,
                }
            } else if let Some(c) = &track.av1_config {
                match (c.monochrome, c.subsampling_x, c.subsampling_y) {
                    (true, ..) => 0,
                    (_, true, true) => 2,
                    (_, true, false) => 4,
                    _ => 8,
                }
            } else {
                8
            };
            2 * picture_pixels(track) * (4 + chroma_quarters) / 4
        };
        let frame_bytes = picture_bytes(track) + alpha.map_or(0, picture_bytes);
        let parallel_budget = if options.max_memory_bytes == 0 {
            PARALLEL_BUDGET_BYTES
        } else {
            PARALLEL_BUDGET_BYTES.min(options.max_memory_bytes)
        };
        let group_bytes = longest.saturating_mul(frame_bytes).max(1);
        let running_max = threads.min((parallel_budget / group_bytes) as usize);
        if running_max < 2 || groups.len() < 2 {
            return None;
        }
        Some(Self {
            group_threads: (threads / running_max.min(groups.len())).max(1),
            todo: groups.into(),
            running: std::collections::VecDeque::new(),
            running_max,
        })
    }

    /// Starts groups until `threads` are running.
    fn fill(
        &mut self,
        track: &Track,
        alpha: Option<&Track>,
        bytes: &[u8],
        max_pixels: u64,
        control: Option<&DecodeControl>,
    ) -> Result<(), Error> {
        if let Some(c) = control {
            c.check()?;
        }
        while self.running.len() < self.running_max {
            let Some(range) = self.todo.pop_front() else {
                break;
            };
            let samples = range
                .clone()
                .map(|i| track.sample_data(bytes, i).map(<[u8]>::to_vec))
                .collect::<Result<Vec<_>, _>>()?;
            let alpha_job = match alpha {
                Some(alpha) => {
                    let config = TrackConfig::from_track(alpha, "alpha sequence")?;
                    let samples = range
                        .clone()
                        .map(|i| alpha.sample_data(bytes, i).map(<[u8]>::to_vec))
                        .collect::<Result<Vec<_>, _>>()?;
                    Some((config, samples))
                }
                None => None,
            };
            let job = GroupJob {
                config: TrackConfig::from_track(track, "sequence")?,
                samples,
                alpha: alpha_job,
                first: range.start,
                max_pixels,
                threads: self.group_threads,
                control: control.cloned(),
            };
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || job.run(&tx));
            self.running.push_back(rx);
        }
        Ok(())
    }

    /// The next decoded frame in decoding order, or `None` after the last one.
    fn next(
        &mut self,
        track: &Track,
        alpha: Option<&Track>,
        bytes: &[u8],
        max_pixels: u64,
        control: Option<&DecodeControl>,
    ) -> Option<DecodedFrame> {
        loop {
            if let Err(e) = self.fill(track, alpha, bytes, max_pixels, control) {
                return Some((usize::MAX, Err(e)));
            }
            let rx = self.running.front()?;
            match rx.recv() {
                Ok(decoded) => return Some(decoded),
                // The group is finished: move on to the next one.
                Err(_) => {
                    self.running.pop_front();
                }
            }
        }
    }
}

/// The error of decoding sample `index`.
#[cfg(feature = "heic")]
fn decode_error(e: crate::hevc::Error, index: usize) -> Error {
    match e {
        crate::hevc::Error::Unimplemented(
            msg @ "picture larger than the configured size limit",
        ) => Error::LimitExceeded(msg),
        crate::hevc::Error::Unimplemented(what) => {
            Error::Unsupported(format!("sequence frame {index}: {what}"))
        }
        e => e.into(),
    }
}

/// The image of a decoded frame of `track`, at its display size, with optional alpha plane,
/// converted on up to `threads` threads.
pub(crate) fn frame_image(
    frame: &NativeFrame,
    alpha: Option<&NativeFrame>,
    track: &Track,
    threads: usize,
) -> Result<Image, Error> {
    let frame = frame.as_view();
    // The track size is the display size; HEVC may code a slightly larger picture.
    let size = |track: u32, coded: u32| if track == 0 { coded } else { track.min(coded) };
    let width = size(track.width, frame.width());
    let height = size(track.height, frame.height());
    let params = ColorParams::from_view(&frame);
    if frame.chroma_format() != 0 {
        crate::check_matrix(params.matrix)?;
    }
    let mut image = frame_view_to_rgba_sized(&frame, params, width, height, threads);
    if let Some(alpha) = alpha {
        let alpha = alpha.as_view();
        crate::attach_alpha_view(&mut image, &alpha, alpha.full_range())?;
        if track.references.iter().any(|(kind, _)| kind.0 == *b"prem") {
            crate::unpremultiply(&mut image);
        }
    }
    Ok(image)
}

impl<'a> TrackFrames<'a> {
    fn new(
        bytes: impl Into<std::borrow::Cow<'a, [u8]>>,
        track: Track,
        start: usize,
        options: &Options,
        control: Option<DecodeControl>,
    ) -> Result<Self, Error> {
        if let Some(c) = &control {
            c.check()?;
        }
        let bytes = bytes.into();
        let max_pixels = options.max_pixels_for::<u16>();
        check_track_size(&track, max_pixels)?;
        let threads = options.threads();
        let config = TrackConfig::from_track(&track, "sequence")?;
        let decoder = new_sequence_decoder(&config, max_pixels, threads, control.as_ref())?;
        let alpha_track = alpha_track(&bytes, &track)?;
        let order: Vec<usize> = track.presentation().into_iter().map(|(i, _)| i).collect();
        let mut rank = vec![usize::MAX; track.samples.len()];
        for (r, i) in track.display_order().into_iter().enumerate() {
            rank[i] = r;
        }
        // Several groups of pictures at once, when decoding the whole sequence and the frames
        // are shown in decoding's direction (an edit list may show a sample again).
        let parallel = if start == 0 && order.windows(2).all(|w| rank[w[0]] < rank[w[1]]) {
            Parallel::new(&track, alpha_track.as_ref(), &bytes, options)
        } else {
            None
        };
        let alpha = match alpha_track {
            Some(alpha_track) => {
                check_track_size(&alpha_track, max_pixels)?;
                let alpha_cfg = TrackConfig::from_track(&alpha_track, "alpha sequence")?;
                let mut alpha_dec =
                    new_sequence_decoder(&alpha_cfg, max_pixels, threads, control.as_ref())?;
                if start > 0 && !alpha_track.samples[start].sync {
                    let alpha_start = alpha_track.samples[..=start]
                        .iter()
                        .rposition(|s| s.sync)
                        .ok_or(Error::Invalid("no keyframe before the alpha frame"))?;
                    for i in alpha_start..start {
                        if let Some(c) = &control {
                            c.check()?;
                        }
                        let data = alpha_track.sample_data(&bytes, i)?;
                        let _ = decode_sample_frame_or_skip(
                            &alpha_cfg,
                            &mut alpha_dec,
                            data,
                            i,
                            max_pixels,
                        )?;
                    }
                }
                Some((alpha_track, alpha_dec))
            }
            None => None,
        };
        let last = track.samples.len().saturating_sub(1);
        Ok(Self {
            parallel,
            max_pixels,
            threads,
            control,
            bytes,
            order,
            rank,
            track,
            decoder,
            alpha,
            next: start,
            last,
            decoded: 0,
            shown: 0,
            pending: Vec::new(),
            pending_pixels: 0,
        })
    }

    /// Restarts decoding at the keyframe before `sample` (one for its alpha plane too), then
    /// decodes up to it, so that `sample` is decoded next.
    fn rewind(&mut self, sample: usize) -> Result<(), Error> {
        let is_sync = |track: &Track, i: usize| track.samples[i].sync;
        let start = (0..=sample)
            .rev()
            .find(|&i| {
                is_sync(&self.track, i) && self.alpha.as_ref().is_none_or(|(t, _)| is_sync(t, i))
            })
            .ok_or(Error::Invalid("no keyframe before the frame"))?;
        let alpha = self
            .alpha
            .as_mut()
            .map(|(track, decoder)| (&*track, decoder));
        for (track, decoder) in [(&self.track, &mut self.decoder)].into_iter().chain(alpha) {
            let config = TrackConfig::from_track(track, "sequence")?;
            *decoder = new_sequence_decoder(
                &config,
                self.max_pixels,
                self.threads,
                self.control.as_ref(),
            )?;
        }
        self.pending.clear();
        self.pending_pixels = 0;
        self.next = start;
        for _ in start..sample {
            self.decode_next(false)?;
        }
        Ok(())
    }

    /// Decodes the next sample; converts it to an image when `convert`.
    fn decode_next(&mut self, convert: bool) -> Result<Option<Image>, Error> {
        if let Some(c) = &self.control {
            c.check()?;
        }
        let index = self.next;
        self.next += 1;
        self.decoded += 1;
        // An edit list can show the last frame of a long group again and again.
        if self.decoded > self.track.samples.len() + self.order.len() + (1 << 16) {
            return Err(Error::Invalid("edit list decodes frames again too often"));
        }
        let config = TrackConfig::from_track(&self.track, "sequence")?;
        let data = self.track.sample_data(&self.bytes, index)?;
        decode_samples_ahead(
            &mut self.decoder,
            samples(&self.track, &self.bytes, index, self.last),
        );
        let Some(frame) =
            decode_sample_frame_or_skip(&config, &mut self.decoder, data, index, self.max_pixels)?
        else {
            if let Some((alpha_track, alpha_dec)) = &mut self.alpha {
                let alpha_cfg = TrackConfig::from_track(alpha_track, "alpha sequence")?;
                let alpha_data = alpha_track.sample_data(&self.bytes, index)?;
                decode_samples_ahead(
                    alpha_dec,
                    samples(alpha_track, &self.bytes, index, self.last),
                );
                let _ = decode_sample_frame_or_skip(
                    &alpha_cfg,
                    alpha_dec,
                    alpha_data,
                    index,
                    self.max_pixels,
                )?;
            }
            return self.decode_next(convert);
        };
        let alpha_frame = match &mut self.alpha {
            Some((alpha_track, alpha_dec)) => {
                let alpha_cfg = TrackConfig::from_track(alpha_track, "alpha sequence")?;
                let alpha_data = alpha_track.sample_data(&self.bytes, index)?;
                decode_samples_ahead(
                    alpha_dec,
                    samples(alpha_track, &self.bytes, index, self.last),
                );
                Some(decode_sample_frame(
                    &alpha_cfg,
                    alpha_dec,
                    alpha_data,
                    index,
                    self.max_pixels,
                )?)
            }
            None => None,
        };
        if convert {
            Ok(Some(frame_image(
                &frame,
                alpha_frame.as_ref(),
                &self.track,
                self.threads,
            )?))
        } else {
            Ok(None)
        }
    }

    /// The next frame in decoding order, with its sample index: from the worker threads, or
    /// decoded here.
    fn next_decoded(&mut self) -> Option<Decoded> {
        if let Some(c) = &self.control
            && let Err(e) = c.check()
        {
            return Some((usize::MAX, Err(e)));
        }
        if let Some(parallel) = &mut self.parallel {
            let alpha_track = self.alpha.as_ref().map(|(t, _)| t);
            let (index, result) = parallel.next(
                &self.track,
                alpha_track,
                &self.bytes,
                self.max_pixels,
                self.control.as_ref(),
            )?;
            return Some((
                index,
                result.and_then(|(f, a)| frame_image(&f, a.as_ref(), &self.track, self.threads)),
            ));
        }
        if self.next >= self.track.samples.len() {
            return None;
        }
        let index = self.next;
        Some((index, self.decode_next(true).map(|i| i.expect("converted"))))
    }
}

impl Iterator for TrackFrames<'_> {
    type Item = Result<Image, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let &sample = self.order.get(self.shown)?;
        if let Some(c) = &self.control
            && let Err(e) = c.check()
        {
            self.shown = self.order.len();
            return Some(Err(e));
        }
        self.shown += 1;
        let ready = self.pending.iter().any(|(i, _)| *i == sample);
        if !ready && self.parallel.is_none() && sample < self.next {
            // Shown again (edit list): decode it again, from its keyframe.
            if let Err(e) = self.rewind(sample) {
                self.shown = self.order.len();
                return Some(Err(e));
            }
        }
        // Decode in decoding order until the frame shown next is ready.
        loop {
            if let Some(k) = self.pending.iter().position(|(i, _)| *i == sample) {
                let image = self.pending.swap_remove(k).1;
                self.pending_pixels -= u64::from(image.width) * u64::from(image.height);
                if let Some(c) = &self.control {
                    c.report(self.shown, self.order.len());
                }
                return Some(Ok(image));
            }
            match self.next_decoded() {
                None => return Some(Err(Error::Invalid("frame missing from the decoding order"))),
                // Keep it only if it is shown later in this pass: not a frame left out by the
                // edit list or by `ctts`, nor one shown again later after a rewind.
                Some((index, Ok(image))) => {
                    let rank = self.rank[index];
                    if index == sample || (rank != usize::MAX && rank > self.rank[sample]) {
                        self.pending_pixels += u64::from(image.width) * u64::from(image.height);
                        self.pending.push((index, image));
                        // `ctts` can put the last frame first: every other one would be held,
                        // and each lookup in `pending` would scan them all.
                        if self.pending_pixels > self.max_pixels.saturating_mul(4)
                            || self.pending.len() > 4096
                        {
                            self.shown = self.order.len();
                            return Some(Err(Error::Invalid(
                                "too many frames held to reorder for display",
                            )));
                        }
                    }
                }
                Some((_, Err(e))) => {
                    // Stop after an error.
                    self.shown = self.order.len();
                    return Some(Err(e));
                }
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.order.len().saturating_sub(self.shown);
        (n, Some(n))
    }
}

#[cfg(all(test, feature = "heic"))]
mod tests {
    use super::*;
    use heifer_isobmff::track::Sample;

    /// A track whose samples are single NAL units of the given types (4-byte lengths), and the
    /// file bytes holding them.
    fn track(samples: &[(u8, bool)]) -> (Track, Vec<u8>) {
        let mut bytes = Vec::new();
        let mut list = Vec::new();
        for &(nal_type, sync) in samples {
            let offset = bytes.len() as u64;
            bytes.extend_from_slice(&[0, 0, 0, 3, nal_type << 1, 1, 0xAB]);
            list.push((offset, sync));
        }
        let mut t = test_track();
        t.samples = list
            .into_iter()
            .map(|(offset, sync)| sample(offset, sync))
            .collect();
        (t, bytes)
    }

    fn sample(offset: u64, sync: bool) -> Sample {
        let mut s = test_track().samples[0];
        s.offset = offset;
        s.size = 7;
        s.sync = sync;
        s
    }

    fn test_track() -> Track {
        let bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/bframes.mp4"),
        )
        .unwrap();
        main_track(&bytes).unwrap().unwrap()
    }

    #[test]
    fn groups_split_at_sync_samples_unless_open() {
        // IDR, TRAIL_R, TRAIL_N, then a CRA with a RADL: three closed groups of pictures.
        let (t, bytes) = track(&[
            (19, true),
            (1, false),
            (0, false),
            (21, true),
            (7, false),
            (19, true),
        ]);
        assert_eq!(closed_gops(&t, &bytes), Some(vec![0..3, 3..5, 5..6]));
        // A RASL picture refers to the group before: no split.
        let (t, bytes) = track(&[(19, true), (1, false), (21, true), (8, false), (1, false)]);
        assert_eq!(closed_gops(&t, &bytes), None);
        // A track that does not start with a sync sample: no split.
        let (t, bytes) = track(&[(1, false), (19, true)]);
        assert_eq!(closed_gops(&t, &bytes), None);
    }

    #[test]
    fn parallel_decoding_is_used_when_it_can_be() {
        let bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/bframes.mp4"),
        )
        .unwrap();
        let t = main_track(&bytes).unwrap().unwrap();
        let options = |n| Options::new().with_max_threads(n);
        assert!(Parallel::new(&t, None, &bytes, &options(2)).is_some());
        // One thread, or a single frame decoded from its keyframe: sequential.
        assert!(Parallel::new(&t, None, &bytes, &options(1)).is_none());
        let frames = TrackFrames::new(bytes.as_slice(), t, 5, &options(4), None).unwrap();
        assert!(frames.parallel.is_none());
        for name in [
            "sea1_animation.heic",
            "candle_animation.heic",
            "rally_burst.heic",
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures")
                .join(name);
            if let Ok(bytes) = std::fs::read(path) {
                let t = main_track(&bytes).unwrap().unwrap();
                eprintln!(
                    "{name}: groups {:?}",
                    closed_gops(&t, &bytes).map(|g| g.len())
                );
            }
        }
    }

    #[test]
    fn edit_lists_skip_and_show_frames_again() {
        let bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/bframes.mp4"),
        )
        .unwrap();
        let plain = main_track(&bytes).unwrap().unwrap();
        let decode = |track: Track| {
            let frames = TrackFrames::new(
                bytes.as_slice(),
                track,
                0,
                &Options::new().with_max_threads(4),
                None,
            )
            .unwrap();
            let parallel = frames.parallel.is_some();
            let images: Vec<Image> = frames.collect::<Result<_, _>>().unwrap();
            (images, parallel)
        };
        let (all, _) = decode(plain.clone());
        assert_eq!(all.len(), 24);
        // Edits selecting display frames 10 to 13, then 2 and 3, inside a B-frame group.
        let (times, order) = (plain.composition_times(), plain.display_order());
        let at = |k: usize| times[order[k]];
        let mut ahead = plain.edits[0];
        ahead.media_time = at(10);
        ahead.duration = at(10).abs_diff(at(14));
        let mut again = ahead;
        again.media_time = at(2);
        again.duration = at(2).abs_diff(at(4));
        let mut edited = plain.clone();
        edited.edits = vec![ahead];
        let (images, parallel) = decode(edited.clone());
        assert!(parallel, "frames shown forward still decode in parallel");
        assert_eq!(images, all[10..14]);
        edited.edits = vec![ahead, again];
        let (images, parallel) = decode(edited);
        assert!(!parallel);
        let expected: Vec<Image> = [10, 11, 12, 13, 2, 3].map(|k| all[k].clone()).into();
        assert_eq!(images, expected);
    }

    #[test]
    fn the_test_stream_has_two_closed_groups() {
        let bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/bframes.mp4"),
        )
        .unwrap();
        let t = main_track(&bytes).unwrap().unwrap();
        assert_eq!(closed_gops(&t, &bytes), Some(vec![0..12, 12..24]));
    }

    /// Found by review: the memory budget believed the track size, which can be missing.
    #[test]
    fn the_memory_budget_uses_the_coded_size() {
        let mut t = test_track();
        let pixels = u64::from(t.width) * u64::from(t.height);
        (t.width, t.height) = (0, 0);
        assert!(picture_pixels(&t) >= pixels);
    }

    /// Found by review: an edit list could decode a long group again for each frame shown.
    #[test]
    fn decoding_again_is_limited() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/bframes.mp4");
        let bytes = std::fs::read(path).unwrap();
        let options = Options::new().with_max_threads(1);
        let mut frames = TrackFrames::new(&bytes[..], test_track(), 0, &options, None).unwrap();
        assert!(frames.next().unwrap().is_ok());
        frames.decoded = 1 << 17;
        assert!(frames.any(|frame| frame.is_err()));
    }

    #[cfg(feature = "encoder")]
    #[test]
    fn premultiplied_colours_are_divided_by_alpha() {
        let mut frame = Image::filled(16, 16, 8, [30, 60, 90, 120]);
        frame.has_alpha = true;
        let frames = vec![frame; 2];
        let bytes = crate::encode_sequence(&frames, &[0.1; 2], &Default::default()).unwrap();
        let decode = |references: &[[u8; 4]], threads| {
            let mut track = main_track(&bytes).unwrap().unwrap();
            let alpha = alpha_track(&bytes, &track).unwrap().unwrap();
            let references = references
                .iter()
                .map(|kind| (FourCC(*kind), vec![alpha.id]));
            track.references.extend(references);
            let options = Options::new().with_max_threads(threads);
            let frames = TrackFrames::new(&bytes[..], track, 0, &options, None).unwrap();
            frames.map(Result::unwrap).collect::<Vec<_>>()
        };
        for threads in [1, 4] {
            let (stored, divided) = (decode(&[], threads), decode(&[*b"prem"], threads));
            assert_eq!(divided.len(), 2);
            for (stored, divided) in stored.iter().zip(&divided) {
                let (p, q) = (&stored.data[..4], &divided.data[..4]);
                assert!((115..=125).contains(&p[3]) && p[3] == q[3]);
                for c in 0..3 {
                    assert_eq!(q[c], (p[c] * 255 + p[3] / 2) / p[3]);
                }
            }
        }
    }
}
