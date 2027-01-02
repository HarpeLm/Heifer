//! Image sequences (`.heics`, bursts, animations): pictures stored as the samples of a track.
//!
//! [`read_sequence`] describes the main sequence track: picture size, frame timing and which
//! frames are keyframes. [`decode_sequence`] decodes every frame in display order, and
//! [`decode_sequence_frame`] one frame, decoding from the keyframe before it.
//!
//! Frames are numbered in display order. With B frames, a file stores them in another
//! (decoding) order, given by the composition offsets of the track (`ctts`).
//!
//! The frames have the transparency of the sequence, stored in another track (`auxl`) or in another
//! layer of the same one, as in the HEVC videos with alpha of Apple devices.
//!
//! A stereo video (MV-HEVC, such as the spatial videos of Apple devices) has two views.
//! [`decode_sequence`] gives the first one, and [`decode_sequence_views`] both.

use crate::control::ControlExt as _;
#[cfg(not(feature = "heic"))]
use crate::hevc::decode_error;
use crate::hevc::{DecodeOptions, SequenceDecoder, decode_sample, layers_of};
use heifer_isobmff::track::{Track, parse_tracks};
use heifer_isobmff::{FourCC, hevc_annex_b};

use crate::color::{ColorParams, NativeFrame, effective_rgb_depth};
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

/// The eye that sees a view of a stereo video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Eye {
    /// The left eye.
    Left,
    /// The right eye.
    Right,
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
    /// The images that [`decode_sequence_views`] gives for each frame, by the eye that sees them,
    /// if known. There is only one, `None`, but in stereo and other multi-view videos.
    pub views: Vec<Option<Eye>>,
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
    let has_alpha = alpha_track(bytes, &track)?.is_some() || layers_of(&track).alpha;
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
        views: layers_of(&track).views,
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
    SequenceFrames::open(bytes, options, None, false)
}

/// Decodes every frame of the main sequence, in display order, with all its views: the images of a
/// frame are in the order of [`SequenceInfo::views`]. A stereo video has two, other files one.
///
/// ```no_run
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let bytes = std::fs::read("spatial.mov")?;
/// if let Some(info) = heifer::read_sequence(&bytes)?
///     && let Some(left) = info.views.iter().position(|eye| *eye == Some(heifer::Eye::Left))
/// {
///     for images in heifer::decode_sequence_views(&bytes)? {
///         println!("{} pixels wide", images?[left].width);
///     }
/// }
/// # Ok(())
/// # }
/// ```
pub fn decode_sequence_views(bytes: &[u8]) -> Result<SequenceViews<'_>, Error> {
    decode_sequence_views_with_options(bytes, &Options::default())
}

/// Like [`decode_sequence_views`], with decoding options.
pub fn decode_sequence_views_with_options<'a>(
    bytes: &'a [u8],
    options: &Options,
) -> Result<SequenceViews<'a>, Error> {
    SequenceFrames::open(bytes, options, None, true).map(SequenceViews)
}

/// Like [`decode_sequence_views_with_options`], with a [`DecodeControl`] for cancellation and
/// progress.
pub fn decode_sequence_views_with_control<'a>(
    bytes: &'a [u8],
    options: &Options,
    control: &DecodeControl,
) -> Result<SequenceViews<'a>, Error> {
    control.check()?;
    SequenceFrames::open(bytes, options, Some(control), true).map(SequenceViews)
}

/// Like [`decode_sequence_with_options`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_sequence_with_control<'a>(
    bytes: &'a [u8],
    options: &Options,
    control: &DecodeControl,
) -> Result<SequenceFrames<'a>, Error> {
    control.check()?;
    SequenceFrames::open(bytes, options, Some(control), false)
}

/// Like [`decode_sequence_with_options`], taking ownership of the file.
#[cfg(feature = "image")]
pub(crate) fn decode_sequence_owned(
    bytes: Vec<u8>,
    options: &Options,
) -> Result<SequenceFrames<'static>, Error> {
    SequenceFrames::open(bytes, options, None, false)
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
    let mut frames = TrackFrames::new(bytes, track, false, options, control.clone(), false)?;
    let start = frames.restart(sample)?;
    frames.last = sample;
    let total = sample - start + 1;
    for step in start..sample {
        frames.decode_next()?;
        if let Some(c) = &control {
            c.report(step - start + 1, total);
        }
    }
    let pictures = frames.decode_next()?.ok_or_else(skipped)?;
    let img = frame_image(&pictures, &frames.track, frames.threads)?;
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
            let data = track.sample_data(bytes, index).ok()?;
            let mut first_picture_type = None;
            for nal in nal_units(data, len_size) {
                let nal = nal?;
                let nal_type = nal_type(nal);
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

/// Bytes of a picture of a track in 16-bit samples: a luma plane and two chroma planes, a quarter,
/// half or full size.
fn picture_bytes(track: &Track) -> u64 {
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
}

/// How many pictures of an HEVC track may be decoded at once: 0 when `SequenceDecoder` does not do
/// it, or when the memory budget has no room for it.
fn pictures_at_once(track: &Track, alpha: Option<&Track>, options: &Options, views: bool) -> usize {
    let layers = layers_of(track);
    let one_layer = !layers.alpha && (!views || layers.views.len() == 1);
    // The alpha track would have as many threads again.
    if track.hevc_config.is_none() || alpha.is_some() || !one_layer || options.threads() < 2 {
        return 0;
    }
    match options.max_memory_bytes {
        0 => usize::MAX,
        // One by one, pictures take as much memory as 18 of them, and 2 more for each one decoded
        // with others.
        bytes => ((bytes / picture_bytes(track)).saturating_sub(18) / 2) as usize,
    }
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
        views: bool,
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
        let frames = TrackFrames::new(bytes, track, true, options, control.cloned(), views)?;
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

/// The frames of an image sequence, decoded one by one with all their views (see
/// [`decode_sequence_views`]).
pub struct SequenceViews<'a>(SequenceFrames<'a>);

impl SequenceViews<'_> {
    /// Number of frames of the sequence.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the sequence has no frame.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for SequenceViews<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SequenceViews").field(&self.0).finish()
    }
}

impl Iterator for SequenceViews<'_> {
    type Item = Result<Vec<Image>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0.0 {
            Frames::Track(frames) => frames.next(),
            #[cfg(feature = "webp")]
            Frames::WebP(frames) => frames.next().map(|image| image.map(|i| vec![i])),
            #[cfg(feature = "png")]
            Frames::Png(frames) => frames.next().map(|image| image.map(|i| vec![i])),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl Iterator for SequenceFrames<'_> {
    type Item = Result<Image, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            Frames::Track(frames) => frames.next().map(|images| images.map(first)),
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
    /// Decoded frames waiting for their turn, `None` for one skipped: as decoded, they take a fifth of
    /// the memory of images.
    pending: Vec<(usize, Option<Pictures>)>,
    /// Pixels of the frames in `pending`.
    pending_pixels: u64,
    /// Groups of pictures decoded on other threads, when the sequence allows it.
    parallel: Option<Parallel>,
    /// Decode all views, and not only the first one.
    views: bool,
    /// HEVC pictures decoded at once ([`pictures_at_once`]).
    at_once: usize,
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

/// What the layers of an HEVC track hold.
pub(crate) struct Layers {
    /// One of them is the alpha plane of the base layer.
    pub alpha: bool,
    /// See [`SequenceInfo::views`].
    pub views: Vec<Option<Eye>>,
}

impl Default for Layers {
    fn default() -> Self {
        Self {
            alpha: false,
            views: vec![None],
        }
    }
}

/// The pictures decoded for a frame.
pub(crate) struct Pictures {
    /// The base layer.
    pub main: NativeFrame,
    /// Its alpha plane, from another layer or track.
    pub alpha: Option<NativeFrame>,
    /// Whether its colours are already multiplied by alpha.
    pub premultiplied: bool,
    /// The other views.
    #[cfg_attr(not(feature = "heic"), allow(dead_code))] // Only HEVC has views.
    pub views: Vec<NativeFrame>,
}

impl Pictures {
    /// Those of all views, and of the alpha plane.
    pub(crate) fn pixels(&self) -> u64 {
        let pictures = std::iter::once(&self.main).chain(&self.views);
        let pictures = pictures.chain(&self.alpha);
        pictures.map(NativeFrame::pixels).sum()
    }

    // Only the video decoders make them.
    #[cfg_attr(not(any(feature = "heic", feature = "avif")), allow(dead_code))]
    pub(crate) fn new(main: NativeFrame) -> Self {
        Self {
            main,
            alpha: None,
            premultiplied: false,
            views: Vec::new(),
        }
    }
}

/// A frame sent back by a group-of-pictures thread: its sample index and decoded pictures.
type DecodedFrame = (usize, Result<Pictures, Error>);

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
    /// Decode all views.
    views: bool,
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
    views: bool,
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
    views: bool,
) -> Result<Pictures, Error> {
    decode_sample_frame_or_skip(config, decoder, data, index, views)?.ok_or_else(skipped)
}

/// The error for a frame that cannot be decoded, because the sequence starts after its references.
pub(crate) fn skipped() -> Error {
    Error::Unsupported(
        "RASL picture after a random access point (its references are missing)".into(),
    )
}

/// The keyframe from which `sample` can be decoded, among those `is_sync` tells. It is the one
/// before the last for a RASL picture (NAL unit types 8 and 9), which refers to the group before
/// its own.
pub(crate) fn start_of(
    track: &Track,
    data: &[u8],
    sample: usize,
    is_sync: impl Fn(usize) -> bool,
) -> Result<usize, Error> {
    let mut starts = (0..=sample).rev().filter(|&i| is_sync(i));
    let last = starts
        .next()
        .ok_or(Error::Invalid("no keyframe before the frame"))?;
    let rasl = track.hevc_config.as_ref().is_some_and(|config| {
        let mut nals = nal_units(data, usize::from(config.nal_length_size));
        nals.any(|nal| nal.is_some_and(|nal| matches!(nal_type(nal), Some(8 | 9))))
    });
    Ok(if rasl {
        starts.next().unwrap_or(last)
    } else {
        last
    })
}

/// The NAL units of an HEVC sample, `None` for one cut short, which ends the list.
fn nal_units(mut data: &[u8], len_size: usize) -> impl Iterator<Item = Option<&[u8]>> {
    std::iter::from_fn(move || {
        let (len, rest) = data.split_at_checked(len_size)?;
        if rest.is_empty() || len_size == 0 {
            return None;
        }
        let len = len
            .iter()
            .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
        let nal = rest.get(..len);
        data = nal.map_or(&[], |_| &rest[len..]);
        Some(nal)
    })
}

fn nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| (b >> 1) & 0x3f)
}

pub(crate) fn decode_sample_frame_or_skip(
    config: &TrackConfig,
    decoder: &mut TrackDecoder,
    data: &[u8],
    index: usize,
    views: bool,
) -> Result<Option<Pictures>, Error> {
    match (config, decoder) {
        (TrackConfig::Hevc(cfg), TrackDecoder::Hevc(dec)) => {
            let stream = hevc_annex_b(&without_sets(cfg), data)?;
            decode_sample(dec, &stream, views).map_err(|e| decode_error(e, index))
        }
        #[cfg(feature = "avif")]
        (TrackConfig::Av1(_), TrackDecoder::Av1(decoder)) => {
            let frame = decoder.decode(data)?.ok_or(Error::Invalid(
                "AV1 sequence sample produced no shown frame",
            ))?;
            Ok(Some(Pictures::new(frame)))
        }
        #[cfg(feature = "avif")]
        _ => unreachable!("decoder kind always matches track config"),
    }
}

/// Parameter sets come from hvcC: the samples hold the NAL units of the pictures only.
fn without_sets(config: &heifer_isobmff::boxes::HevcConfig) -> heifer_isobmff::boxes::HevcConfig {
    let mut config = config.clone();
    config.nal_units.clear();
    config
}

/// Decodes some of the next `samples` at once, when it is faster: decoding them one by one then
/// takes what is ready. For HEVC, `at_once` is how many ([`pictures_at_once`]).
fn decode_samples_ahead<'a>(
    config: &TrackConfig,
    decoder: &mut TrackDecoder,
    samples: impl Iterator<Item = &'a [u8]>,
    at_once: usize,
) {
    match (config, decoder) {
        (TrackConfig::Hevc(cfg), TrackDecoder::Hevc(decoder)) => {
            let ready = decoder.pictures_ahead();
            let mut samples = samples.take(at_once).skip(ready).peekable();
            let Some(mut data) = samples.next() else {
                return;
            };
            // A picture alone has all the threads for itself.
            if ready == 0 && samples.peek().is_none() {
                return;
            }
            let config = without_sets(cfg);
            while hevc_annex_b(&config, data).is_ok_and(|stream| decoder.decode_ahead(&stream))
                && let Some(next) = samples.next()
            {
                data = next;
            }
        }
        #[cfg(feature = "avif")]
        (TrackConfig::Av1(_), TrackDecoder::Av1(decoder)) => decoder.decode_ahead(samples),
        #[cfg(feature = "avif")]
        _ => unreachable!("decoder kind always matches track config"),
    }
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
            let mut pictures = match &mut decoder {
                Ok(dec) => {
                    let next = self.samples[k..].iter().map(Vec::as_slice);
                    decode_samples_ahead(&self.config, dec, next, 0);
                    decode_sample_frame(&self.config, dec, data, index, self.views)
                }
                Err(e) => Err(decode_setup_error(e)),
            };
            if let (Ok(pictures), Some((cfg, samples)), Some(dec)) =
                (&mut pictures, &self.alpha, &mut alpha_decoder)
            {
                let alpha = match dec {
                    Ok(dec) => {
                        let next = samples[k..].iter().map(Vec::as_slice);
                        decode_samples_ahead(cfg, dec, next, 0);
                        decode_sample_frame(cfg, dec, &samples[k], index, false)
                    }
                    Err(e) => Err(decode_setup_error(e)),
                };
                match alpha {
                    Ok(alpha) => pictures.alpha = Some(alpha.main),
                    Err(e) => {
                        let _ = tx.send((index, Err(e)));
                        return;
                    }
                }
            }
            let failed = pictures.is_err();
            if tx.send((index, pictures)).is_err() || failed {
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
    fn new(
        track: &Track,
        alpha: Option<&Track>,
        bytes: &[u8],
        options: &Options,
        views: bool,
    ) -> Option<Self> {
        let threads = options.threads();
        // Decoding pictures at once takes less memory, and less time but for small ones. The decoder
        // does not do it for the largest ones.
        if pictures_at_once(track, alpha, options, views) > 0
            && (1 << 18..=1 << 25).contains(&picture_pixels(track))
        {
            return None;
        }
        let groups = closed_gops(track, bytes)?;
        if let Some(alpha) = alpha
            && closed_gops(alpha, bytes).as_ref() != Some(&groups)
        {
            return None;
        }
        let longest = groups.iter().map(|g| g.len()).max().unwrap_or(1) as u64;
        let layers = layers_of(track);
        // An alpha layer has no chroma.
        let pictures = if views { layers.views.len() } else { 1 } + usize::from(layers.alpha);
        let frame_bytes = picture_bytes(track) * pictures as u64 + alpha.map_or(0, picture_bytes);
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
            views,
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
                views: self.views,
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

/// The images of a decoded frame of `track`, one for each view, converted on up to `threads`
/// threads.
fn frame_images(pictures: &Pictures, track: &Track, threads: usize) -> Result<Vec<Image>, Error> {
    let mut images = vec![frame_image(pictures, track, threads)?];
    for view in &pictures.views {
        images.push(picture_image(view, track, threads)?);
    }
    Ok(images)
}

/// The image of the first view, which there always is.
fn first(mut images: Vec<Image>) -> Image {
    images.swap_remove(0)
}

/// The image of the first view of a decoded frame of `track`, with its alpha plane if any.
pub(crate) fn frame_image(
    pictures: &Pictures,
    track: &Track,
    threads: usize,
) -> Result<Image, Error> {
    let mut image = picture_image(&pictures.main, track, threads)?;
    if let Some(alpha) = &pictures.alpha {
        let alpha = alpha.as_view();
        crate::attach_alpha_view(&mut image, &alpha, alpha.full_range())?;
        if pictures.premultiplied || track.references.iter().any(|(kind, _)| kind.0 == *b"prem") {
            crate::unpremultiply(&mut image);
        }
    }
    Ok(image)
}

/// The image of a decoded picture of `track`, at its display size.
fn picture_image(frame: &NativeFrame, track: &Track, threads: usize) -> Result<Image, Error> {
    let (view, ..) = frame.view_at(0);
    // The track size is the display size; HEVC may code a slightly larger picture.
    let size = |track: u32, coded: u32| if track == 0 { coded } else { track.min(coded) };
    let width = size(track.width, view.width());
    let height = size(track.height, view.height());
    let params = ColorParams::from_view(&view);
    if view.chroma_format() != 0 {
        crate::check_matrix(params.matrix)?;
    }
    Ok(frame.to_rgba_sized(params, width, height, threads))
}

impl<'a> TrackFrames<'a> {
    fn new(
        bytes: impl Into<std::borrow::Cow<'a, [u8]>>,
        track: Track,
        whole: bool,
        options: &Options,
        control: Option<DecodeControl>,
        views: bool,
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
        let parallel = if whole && order.windows(2).all(|w| rank[w[0]] < rank[w[1]]) {
            Parallel::new(&track, alpha_track.as_ref(), &bytes, options, views)
        } else {
            None
        };
        let at_once = pictures_at_once(&track, alpha_track.as_ref(), options, views);
        let alpha = match alpha_track {
            Some(alpha_track) => {
                check_track_size(&alpha_track, max_pixels)?;
                let alpha_cfg = TrackConfig::from_track(&alpha_track, "alpha sequence")?;
                let alpha_dec =
                    new_sequence_decoder(&alpha_cfg, max_pixels, threads, control.as_ref())?;
                Some((alpha_track, alpha_dec))
            }
            None => None,
        };
        let last = track.samples.len().saturating_sub(1);
        Ok(Self {
            parallel,
            views,
            at_once,
            max_pixels,
            threads,
            control,
            bytes,
            order,
            rank,
            track,
            decoder,
            alpha,
            next: 0,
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
        for _ in self.restart(sample)?..sample {
            self.decode_next()?;
        }
        Ok(())
    }

    /// Restarts decoding at the keyframe from which `sample` can be decoded, and returns it.
    fn restart(&mut self, sample: usize) -> Result<usize, Error> {
        let data = self.track.sample_data(&self.bytes, sample)?;
        let start = start_of(&self.track, data, sample, |i| {
            let alpha = self.alpha.as_ref();
            self.track.samples[i].sync && alpha.is_none_or(|(t, _)| t.samples[i].sync)
        })?;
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
        Ok(start)
    }

    /// Decodes the next sample: `None` for a picture to skip, whose references come before the
    /// start of decoding.
    fn decode_next(&mut self) -> Result<Option<Pictures>, Error> {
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
            &config,
            &mut self.decoder,
            samples(&self.track, &self.bytes, index, self.last),
            self.at_once,
        );
        let Some(mut pictures) =
            decode_sample_frame_or_skip(&config, &mut self.decoder, data, index, self.views)?
        else {
            if let Some((alpha_track, alpha_dec)) = &mut self.alpha {
                let alpha_cfg = TrackConfig::from_track(alpha_track, "alpha sequence")?;
                let alpha_data = alpha_track.sample_data(&self.bytes, index)?;
                decode_samples_ahead(
                    &alpha_cfg,
                    alpha_dec,
                    samples(alpha_track, &self.bytes, index, self.last),
                    0,
                );
                let _ =
                    decode_sample_frame_or_skip(&alpha_cfg, alpha_dec, alpha_data, index, false)?;
            }
            return Ok(None);
        };
        if let Some((alpha_track, alpha_dec)) = &mut self.alpha {
            let alpha_cfg = TrackConfig::from_track(alpha_track, "alpha sequence")?;
            let alpha_data = alpha_track.sample_data(&self.bytes, index)?;
            decode_samples_ahead(
                &alpha_cfg,
                alpha_dec,
                samples(alpha_track, &self.bytes, index, self.last),
                0,
            );
            let alpha = decode_sample_frame(&alpha_cfg, alpha_dec, alpha_data, index, false)?;
            pictures.alpha = Some(alpha.main);
        }
        Ok(Some(pictures))
    }

    /// The next frame in decoding order, with its sample index: from the worker threads, or
    /// decoded here.
    fn next_decoded(&mut self) -> Option<(usize, Result<Option<Pictures>, Error>)> {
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
            return Some((index, result.map(Some)));
        }
        if self.next >= self.track.samples.len() {
            return None;
        }
        let index = self.next;
        Some((index, self.decode_next()))
    }

    /// The next frame in display order, without images when it had to be skipped.
    fn next_shown(&mut self) -> Option<Result<Vec<Image>, Error>> {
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
                let pictures = self.pending.swap_remove(k).1;
                self.pending_pixels -= pictures.as_ref().map_or(0, Pictures::pixels);
                let images = pictures.map(|p| frame_images(&p, &self.track, self.threads));
                let images = images.unwrap_or(Ok(Vec::new()));
                if images.is_err() {
                    self.shown = self.order.len();
                    return Some(images);
                }
                if let Some(c) = &self.control {
                    c.report(self.shown, self.order.len());
                }
                return Some(images);
            }
            match self.next_decoded() {
                None => return Some(Err(Error::Invalid("frame missing from the decoding order"))),
                // Keep it only if it is shown later in this pass: not a frame left out by the
                // edit list or by `ctts`, nor one shown again later after a rewind.
                Some((index, Ok(pictures))) => {
                    let rank = self.rank[index];
                    if index == sample || (rank != usize::MAX && rank > self.rank[sample]) {
                        self.pending_pixels += pictures.as_ref().map_or(0, Pictures::pixels);
                        self.pending.push((index, pictures));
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
}

impl Iterator for TrackFrames<'_> {
    type Item = Result<Vec<Image>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let images = self.next_shown()?;
            // The first pictures of a sequence cut out of a longer one can lack their references.
            if !images.as_ref().is_ok_and(Vec::is_empty) {
                return Some(images);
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
    fn several_pictures_are_decoded_at_once_when_they_can_be() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/bframes.mp4");
        let bytes = std::fs::read(path).unwrap();
        let options = |n| Options::new().with_max_threads(n);
        // How many of them once the first one is there.
        let ahead = |options: Options, last| {
            let t = main_track(&bytes).unwrap().unwrap();
            let mut frames = TrackFrames::new(&bytes[..], t, false, &options, None, false).unwrap();
            frames.last = last;
            frames.decode_next().unwrap();
            match frames.decoder {
                TrackDecoder::Hevc(decoder) => decoder.pictures_ahead(),
                #[cfg(feature = "avif")]
                TrackDecoder::Av1(_) => unreachable!("an HEVC track"),
            }
        };
        assert!(ahead(options(4), 23) > 2);
        assert_eq!(ahead(options(1), 23), 0);
        // None after the only frame to show, and none for a frame alone.
        assert_eq!(ahead(options(4), 1), 1);
        assert_eq!(ahead(options(4), 0), 0);
        // As many as the memory budget has room for: 20 pictures, or 26 for four at once.
        let picture = picture_bytes(&main_track(&bytes).unwrap().unwrap());
        let budget = |pictures| options(4).with_max_memory_bytes(pictures * picture);
        assert_eq!(ahead(budget(20), 23), 0);
        assert_eq!(ahead(budget(26), 23), 3);
        // Groups of pictures when these are small.
        let groups = |width, threads| {
            let mut t = main_track(&bytes).unwrap().unwrap();
            t.width = width;
            Parallel::new(&t, None, &bytes, &options(threads), false).is_some()
        };
        assert!(groups(128, 2) && !groups(128, 1) && !groups(1920, 2));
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
                true,
                &Options::new().with_max_threads(4),
                None,
                false,
            )
            .unwrap();
            frames.collect::<Result<Vec<Vec<Image>>, _>>().unwrap()
        };
        let all = decode(plain.clone());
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
        assert_eq!(decode(edited.clone()), all[10..14]);
        edited.edits = vec![ahead, again];
        let images = decode(edited);
        let expected: Vec<Vec<Image>> = [10, 11, 12, 13, 2, 3].map(|k| all[k].clone()).into();
        assert_eq!(images, expected);
    }

    /// The first pictures shown after a keyframe can refer to those before it: a video cut there
    /// lacks them, and starts with the keyframe.
    #[test]
    fn a_video_cut_at_an_open_group_skips_what_it_cannot_show() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/mv_hevc.mov");
        let bytes = std::fs::read(path).unwrap();
        let plain = main_track(&bytes).unwrap().unwrap();
        let start = plain.samples.iter().rposition(|s| s.sync).unwrap();
        let options = Options::new().with_max_threads(4);
        let decode = |track: Track| {
            let frames = TrackFrames::new(&bytes[..], track, true, &options, None, true).unwrap();
            frames.collect::<Result<Vec<_>, _>>().unwrap()
        };
        let all = decode(plain.clone());
        let mut cut = plain;
        cut.samples.drain(..start);
        cut.edits.clear();
        let shown = cut.samples.len();
        let images = decode(cut.clone());
        assert!(images.len() < shown && !images.is_empty());
        assert_eq!(images, all[all.len() - images.len()..]);
        let mut frames = TrackFrames::new(&bytes[..], cut, false, &options, None, true).unwrap();
        frames.restart(1).unwrap();
        frames.decode_next().unwrap();
        assert!(frames.decode_next().unwrap().is_none());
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
        let mut frames =
            TrackFrames::new(&bytes[..], test_track(), true, &options, None, false).unwrap();
        assert!(frames.next().unwrap().is_ok());
        frames.decoded = 1 << 17;
        assert!(frames.any(|frame| frame.is_err()));
    }

    #[cfg(all(feature = "heic", feature = "heic-encoder"))]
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
            let frames = TrackFrames::new(&bytes[..], track, true, &options, None, false).unwrap();
            frames
                .map(|images| first(images.unwrap()))
                .collect::<Vec<_>>()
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

    #[cfg(all(feature = "heic", feature = "heic-encoder"))]
    #[test]
    fn alpha_planes_of_waiting_frames_are_counted() {
        const FRAMES: usize = 64;
        let video = |side| {
            let frames = vec![Image::filled(side, side, 8, [30, 60, 90, 255]); FRAMES];
            let bytes = crate::encode_sequence(&frames, &[0.1; FRAMES], &Default::default());
            let bytes = bytes.unwrap();
            let track = main_track(&bytes).unwrap().unwrap();
            (bytes, track)
        };
        let ((mut bytes, mut main), (more, mut alpha)) = (video(16), video(256));
        for sample in &mut alpha.samples {
            sample.offset += bytes.len() as u64;
        }
        bytes.extend(more);
        // The last sample is shown first.
        let whole = 1_000_000;
        for sample in &mut main.samples[..FRAMES - 1] {
            sample.composition_offset = 2 * whole;
        }
        main.edits.clear();
        let max_pixels = 1 << 16;
        let options = Options::new()
            .with_max_threads(1)
            .with_max_pixels(max_pixels);
        let mut frames = TrackFrames::new(&bytes[..], main, false, &options, None, false).unwrap();
        let config = TrackConfig::from_track(&alpha, "alpha").unwrap();
        let decoder = new_sequence_decoder(&config, max_pixels, 1, None).unwrap();
        frames.alpha = Some((alpha, decoder));
        let first = frames.next().unwrap();
        let held: u64 = (frames.pending.iter())
            .filter_map(|(_, p)| p.as_ref()?.alpha.as_ref())
            .map(NativeFrame::pixels)
            .sum();
        assert!(first.is_err() && held <= 5 * max_pixels, "{held}");
    }
}
