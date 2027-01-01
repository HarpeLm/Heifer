//! Decoding of a complete still picture from an HEVC Annex B bitstream.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::inter::SliceRefs;
use crate::nal::{NalHeader, NalUnit, NalUnitType, is_read, split_annex_b, unescape_rbsp};
use crate::params::{ParameterSets, Pps, Sps};
pub use crate::recon::{CropWindow, DecodedFrameView, Frame, Frame8, TakeRows};
use crate::recon::{Reconstructor, ReconstructorBuffers, RowTaker};
use crate::refs::{RefPic, slice_lists};
use crate::scan::tiles_fit;
use crate::sei::{PictureHash, parse_picture_hash};
use crate::sequence::SequenceDecoder;
use crate::slice::{SliceHeader, SliceType};
use crate::syntax::{Picture, PictureBuffers, decode_slice_segment};
use crate::wavefront;
use crate::{Cancel, Error};

/// Options for [`decode_picture`].
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct DecodeOptions {
    /// Skip the in-loop filters (deblocking and SAO). Useful for debugging.
    pub skip_loop_filters: bool,
    /// Check the decoded picture against the hash SEI message, when the stream has one, and
    /// fail with [`Error::HashMismatch`] if it differs.
    pub verify_hash: bool,
    /// Maximum picture size, in luma samples, accepted before allocating memory (protects
    /// against malicious streams). `0` means [`DEFAULT_MAX_PIXELS`].
    pub max_pixels: u64,
    /// Number of threads that may share the work of a large picture; `0` and `1` use only the
    /// calling thread. The picture is the same whatever the number.
    pub max_threads: usize,
}

/// Construction methods: they keep working when new options are added, unlike a struct
/// literal, so prefer them to setting the fields directly.
impl DecodeOptions {
    /// The default options: loop filters on, no hash check, the default size limit.
    pub const fn new() -> Self {
        Self {
            skip_loop_filters: false,
            verify_hash: false,
            max_pixels: 0,
            max_threads: 1,
        }
    }

    /// Sets [`skip_loop_filters`](Self::skip_loop_filters).
    #[must_use]
    pub const fn with_skip_loop_filters(mut self, skip: bool) -> Self {
        self.skip_loop_filters = skip;
        self
    }

    /// Sets [`verify_hash`](Self::verify_hash).
    #[must_use]
    pub const fn with_verify_hash(mut self, verify: bool) -> Self {
        self.verify_hash = verify;
        self
    }

    /// Sets [`max_pixels`](Self::max_pixels): `0` means [`DEFAULT_MAX_PIXELS`].
    #[must_use]
    pub const fn with_max_pixels(mut self, max_pixels: u64) -> Self {
        self.max_pixels = max_pixels;
        self
    }

    /// Sets [`max_threads`](Self::max_threads).
    #[must_use]
    pub const fn with_max_threads(mut self, max_threads: usize) -> Self {
        self.max_threads = max_threads;
        self
    }
}

/// Default limit on the picture size: 2^27 luma samples (e.g. 16384×8192), well above the
/// largest HEVC level (8192×4320) and HEIF tiles.
pub const DEFAULT_MAX_PIXELS: u64 = 1 << 27;

/// Result of the decoded picture hash check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashCheck {
    /// The stream has no decoded picture hash for this picture, or checking was not requested.
    NotChecked,
    /// The decoded picture matches the hash (MD5, CRC or checksum).
    Verified(&'static str),
}

/// Reusable scratch buffers for decoding many pictures (such as tiles of a grid) on one
/// thread without repeating picture/plane heap allocations.
#[derive(Debug, Default)]
pub struct DecodeWorkspace {
    pic: PictureBuffers,
    recon: ReconstructorBuffers,
    cropped: Frame,
    frame8: Frame8,
    sao_scratch8: Vec<u8>,
    cancel: Cancel,
}

impl DecodeWorkspace {
    /// Decoding with this workspace fails with [`Error::Cancelled`] soon after `flag` becomes
    /// `true`: it is read at each row of coding tree blocks.
    pub fn set_cancel(&mut self, flag: Arc<AtomicBool>) {
        self.cancel = Cancel(Some(flag), None);
    }
}

/// The threads worth using for a picture, `max_threads` at most: they only pay for themselves on
/// pictures of some size.
pub(crate) fn picture_threads(sps: &Sps, max_threads: usize) -> usize {
    // The pictures of the fuzzer and of the tests are small: they would never use threads.
    const PIXELS_PER_THREAD: usize = if cfg!(test) {
        1 << 6
    } else if cfg!(fuzzing) {
        1 << 10
    } else {
        1 << 17
    };
    let (w, h) = (
        sps.pic_width_in_luma_samples,
        sps.pic_height_in_luma_samples,
    );
    max_threads.min(w as usize * h as usize / PIXELS_PER_THREAD)
}

/// The number of entries of the reference lists of a slice whose only reference is the picture it
/// belongs to; `None` if it is an I slice or if the picture cannot be its own reference.
fn own_references(header: &SliceHeader, pps: &Pps) -> Result<Option<[usize; 2]>, Error> {
    if header.slice_type == SliceType::I || !pps.scc_extension.curr_pic_ref_enabled_flag {
        return Ok(None);
    }
    if header.slice_temporal_mvp_enabled_flag {
        return Err(Error::Invalid("the collocated picture is the current one"));
    }
    let current = RefPic {
        slot: 0,
        poc: 0,
        long_term: true,
    };
    let lists = slice_lists(header, 0, &[], &[current], [&[], &[]], true)?;
    Ok(Some(lists.map(|list| list.len())))
}

struct DecodeMeta {
    is_u8: bool,
    crop: CropWindow,
    has_crop: bool,
    check: HashCheck,
}

enum ReconState<'a> {
    U8 {
        recon: Reconstructor<'a, Frame8>,
        orig_frame: Frame,
        orig_sao: Vec<u16>,
    },
    U16(Reconstructor<'a, Frame>),
}

impl<'a> ReconState<'a> {
    fn set_cancel(&mut self, cancel: Cancel) {
        match self {
            Self::U8 { recon, .. } => recon.cancel = cancel,
            Self::U16(recon) => recon.cancel = cancel,
        }
    }

    fn set_threads(&mut self, max_threads: usize, filter: bool) {
        match self {
            Self::U8 { recon, .. } => recon.set_decoding_threads(max_threads, filter),
            Self::U16(recon) => recon.set_decoding_threads(max_threads, filter),
        }
    }

    fn threads(&self) -> usize {
        match self {
            Self::U8 { recon, .. } => recon.threads,
            Self::U16(recon) => recon.threads,
        }
    }

    /// Decodes a picture by rows of CTBs, and tells whether it worked.
    fn decode_rows(&mut self, header: &SliceHeader, qp: i32, rows: &[&[u8]], filter: bool) -> bool {
        match self {
            Self::U8 { recon, .. } => wavefront::decode(recon, header, qp, rows, None, filter),
            Self::U16(recon) => wavefront::decode(recon, header, qp, rows, None, filter),
        }
        .is_ok()
    }

    fn start_slice(&mut self, header: &SliceHeader) {
        match self {
            Self::U8 { recon, .. } => recon.start_slice(header),
            Self::U16(recon) => recon.start_slice(header),
        }
    }

    fn decode_slice(
        &mut self,
        pic: &mut Picture<'_>,
        header: &SliceHeader,
        qp: i32,
        data: &[u8],
    ) -> Result<(), Error> {
        let active = own_references(header, pic.pps)?;
        let refs = active.map(|n| SliceRefs {
            poc: 0,
            lists: n.map(|n| &[0; 16][..n]),
            long_term: n.map(|n| &[true; 16][..n]),
            col: None,
            collocated_from_l0: true,
            no_backward_pred: true,
            pic_size: (
                pic.sps.pic_width_in_luma_samples,
                pic.sps.pic_height_in_luma_samples,
            ),
            log2_ctb: pic.sps.log2_ctb_size,
        });
        let lists = active.map_or_else(Default::default, |n| n.map(|n| vec![(None, 0, true); n]));
        let weights = [header.pred_weights.clone(), header.pred_weights_l1.clone()];
        match self {
            Self::U8 { recon, .. } => {
                recon.set_grids();
                recon.set_references(lists, weights);
                decode_slice_segment(pic, header, qp, data, refs.as_ref(), recon)?;
                if let Some(e) = recon.error.take() {
                    return Err(e);
                }
            }
            Self::U16(recon) => {
                recon.set_grids();
                recon.set_references(lists, weights);
                decode_slice_segment(pic, header, qp, data, refs.as_ref(), recon)?;
                if let Some(e) = recon.error.take() {
                    return Err(e);
                }
            }
        }
        Ok(())
    }
}

/// Decodes the first picture of an HEVC Annex B bitstream (as produced by
/// `heifer_isobmff::HeifFile::hevc_bitstream`), cropped to its conformance window.
pub fn decode_picture(stream: &[u8], options: DecodeOptions) -> Result<Frame, Error> {
    decode_picture_checked(stream, options).map(|(frame, _)| frame)
}

/// Like [`decode_picture`], also reporting whether the decoded picture hash was verified.
pub fn decode_picture_checked(
    stream: &[u8],
    options: DecodeOptions,
) -> Result<(Frame, HashCheck), Error> {
    let mut workspace = DecodeWorkspace::default();
    let meta = decode_units_with_workspace(
        None,
        split_annex_b(stream),
        options,
        &mut workspace,
        false,
        None,
    )?;
    let frame = if meta.has_crop {
        workspace.cropped
    } else {
        workspace.recon.frame
    };
    Ok((frame, meta.check))
}

/// Like [`decode_picture_checked`], reusing heap allocations in `workspace` and borrowing the
/// decoded frame from it.
pub fn decode_picture_into<'w>(
    stream: &[u8],
    options: DecodeOptions,
    workspace: &'w mut DecodeWorkspace,
) -> Result<(&'w Frame, HashCheck), Error> {
    let meta =
        decode_units_with_workspace(None, split_annex_b(stream), options, workspace, false, None)?;
    let frame = if meta.has_crop {
        &workspace.cropped
    } else {
        &workspace.recon.frame
    };
    Ok((frame, meta.check))
}

/// Like [`decode_picture_into`], decoding 8-bit pictures directly into `u8` planes and returning
/// a borrowed [`DecodedFrameView`] with its conformance [`CropWindow`] instead of copying out
/// cropped planes. Those whose colour planes are coded apart, which are rare, come in `u16`.
pub fn decode_picture_view_into<'w>(
    stream: &[u8],
    options: DecodeOptions,
    workspace: &'w mut DecodeWorkspace,
) -> Result<(DecodedFrameView<'w>, HashCheck), Error> {
    decode_units_view_into(split_annex_b(stream), options, workspace)
}

/// Like [`decode_picture_view_into`], from the NAL units of the picture, without start codes: a
/// container that stores them apart does not have to join them.
pub fn decode_units_view_into<'n, 'w>(
    units: impl IntoIterator<Item = &'n [u8]>,
    options: DecodeOptions,
    workspace: &'w mut DecodeWorkspace,
) -> Result<(DecodedFrameView<'w>, HashCheck), Error> {
    let meta = decode_units_with_workspace(None, units, options, workspace, true, None)?;
    let view = if meta.is_u8 {
        DecodedFrameView::U8(&workspace.frame8, meta.crop)
    } else {
        DecodedFrameView::U16(&workspace.recon.frame, meta.crop)
    };
    Ok((view, meta.check))
}

/// Parses base-layer parameter sets from an `hvcC` NAL unit list using the same NAL filter
/// as [`decode_units_view_into`], so a container can cache them across grid tiles.
#[doc(hidden)]
pub fn parse_base_parameter_sets(units: &[Vec<u8>]) -> Result<ParameterSets, Error> {
    parse_base_parameter_sets_with_cancel(units, None)
}

/// Like [`parse_base_parameter_sets`], honouring an optional cancellation flag.
#[doc(hidden)]
pub fn parse_base_parameter_sets_with_cancel(
    units: &[Vec<u8>],
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<ParameterSets, Error> {
    let mut sets = ParameterSets::default();
    sets.add_raw_units(units.iter().map(Vec::as_slice), true, cancel)?;
    Ok(sets)
}

/// Like [`decode_units_view_into`], starting from already-parsed parameter sets (such as a shared
/// `hvcC` box across grid tiles) so they are not re-parsed for every tile.
#[doc(hidden)]
pub fn decode_units_with_sets_view_into<'n, 'w>(
    base_sets: &ParameterSets,
    units: impl IntoIterator<Item = &'n [u8]>,
    options: DecodeOptions,
    workspace: &'w mut DecodeWorkspace,
) -> Result<(DecodedFrameView<'w>, HashCheck), Error> {
    let meta = decode_units_with_workspace(Some(base_sets), units, options, workspace, true, None)?;
    let view = if meta.is_u8 {
        DecodedFrameView::U8(&workspace.frame8, meta.crop)
    } else {
        DecodedFrameView::U16(&workspace.recon.frame, meta.crop)
    };
    Ok((view, meta.check))
}

/// Like [`decode_units_with_sets_view_into`], for who reads the picture from the top down: `rows`
/// takes some as soon as they are decoded, if they are decoded in order, and the memory of a large
/// picture is then not needed. The last call gives all that are left. An error may come after some.
#[doc(hidden)]
pub fn decode_units_by_rows<'n>(
    base_sets: Option<&ParameterSets>,
    units: impl IntoIterator<Item = &'n [u8]>,
    options: DecodeOptions,
    workspace: &mut DecodeWorkspace,
    rows: &mut TakeRows<'_>,
) -> Result<(), Error> {
    let meta =
        decode_units_with_workspace(base_sets, units, options, workspace, true, Some(&mut *rows))?;
    let view = if meta.is_u8 {
        DecodedFrameView::U8(&workspace.frame8, meta.crop)
    } else {
        DecodedFrameView::U16(&workspace.recon.frame, meta.crop)
    };
    if rows(&view, view.height()) {
        Ok(())
    } else {
        Err(Error::Cancelled)
    }
}

fn check_hash(
    hash: &Option<PictureHash>,
    skip_loop_filters: bool,
    compute: impl FnOnce(&PictureHash) -> PictureHash,
) -> Result<HashCheck, Error> {
    let _ = &compute;
    match hash {
        Some(expected) if !skip_loop_filters => {
            if compute(expected) != *expected {
                return Err(Error::HashMismatch(expected.kind()));
            }
            Ok(HashCheck::Verified(expected.kind()))
        }
        _ => Ok(HashCheck::NotChecked),
    }
}

/// Bytes of a slice that nearly always hold its header.
const SLICE_START: usize = 1 << 16;

fn decode_units_with_workspace<'n>(
    base_sets: Option<&ParameterSets>,
    units: impl IntoIterator<Item = &'n [u8]>,
    options: DecodeOptions,
    ws: &mut DecodeWorkspace,
    allow_u8: bool,
    mut rows_to: Option<&mut TakeRows<'_>>,
) -> Result<DecodeMeta, Error> {
    let mut nals: Vec<(&[u8], NalUnit<'_>)> = Vec::new();
    for (idx, nal) in units.into_iter().filter(|nal| is_read(nal)).enumerate() {
        if idx & 255 == 0 {
            ws.cancel.check()?;
        }
        let header = NalHeader::parse(nal)?;
        // Other layers hold an alpha plane or more views: a decoder of one layer drops them (§F.8.1).
        if header.layer_id != 0 {
            continue;
        }
        // The rows of a wavefront are unescaped one by one: the start tells if it is one.
        let end = if header.unit_type.is_slice() {
            nal.len().min(SLICE_START)
        } else {
            nal.len()
        };
        let rbsp = unescape_rbsp(&nal[2..end]);
        nals.push((nal, NalUnit { header, rbsp }));
    }
    // Parameter sets are activated in stream order: those sent before the first slice are
    // used for the first picture (later ones may redefine the same IDs for following pictures).
    let has_leading_ps = nals
        .iter()
        .take_while(|(_, n)| !n.header.unit_type.is_slice())
        .any(|(_, n)| {
            matches!(
                n.header.unit_type,
                NalUnitType::Vps | NalUnitType::Sps | NalUnitType::Pps
            )
        });
    let sets: Cow<'_, ParameterSets> = match (base_sets, has_leading_ps) {
        (Some(base), false) => Cow::Borrowed(base),
        (base, _) => {
            let (_, first) = nals
                .iter()
                .find(|(_, n)| n.header.unit_type.is_slice())
                .ok_or(Error::Invalid("no slice in bitstream"))?;
            let leading = nals
                .iter()
                .map(|(_, n)| n)
                .take_while(|n| !n.header.unit_type.is_slice());
            let cancel = ws.cancel.flag();
            Cow::Owned(ParameterSets::of_picture(base, leading, first, cancel)?)
        }
    };

    let mut state: Option<(Picture<'_>, ReconState<'_>)> = None;
    let mut previous: Option<SliceHeader> = None;
    let mut hash: Option<PictureHash> = None;
    for (escaped, nal) in &nals {
        match nal.header.unit_type {
            // The hash of a picture is sent in a suffix SEI after its slices.
            NalUnitType::SuffixSei if hash.is_none() && options.verify_hash => {
                if let Some((pic, _)) = &state {
                    let components = if pic.sps.chroma_format_idc == 0 { 1 } else { 3 };
                    hash = parse_picture_hash(&nal.rbsp, components)?;
                }
                continue;
            }
            t if !t.is_slice() => continue,
            _ => {}
        }
        // first_slice_segment_in_pic_flag is the first bit: stop before parsing the next
        // picture's header, which may use inter prediction.
        let first_in_pic = nal.rbsp.first().is_some_and(|b| b & 0x80 != 0);
        if first_in_pic && state.is_some() {
            break; // Only the first picture is decoded.
        }
        let parse = |rbsp: &[u8]| SliceHeader::parse(rbsp, &nal.header, &sets, previous.as_ref());
        let whole = || {
            if escaped.len() > SLICE_START {
                unescape_rbsp(&escaped[2..])
            } else {
                Cow::Borrowed(&nal.rbsp[..])
            }
        };
        let header = match parse(&nal.rbsp) {
            Err(_) if escaped.len() > SLICE_START => parse(&whole())?,
            header => header?,
        };
        let (pps, sps) = sets.get(usize::from(header.slice_pic_parameter_set_id))?;
        let max_pixels = if options.max_pixels == 0 {
            DEFAULT_MAX_PIXELS
        } else {
            options.max_pixels
        };
        if u64::from(sps.pic_width_in_luma_samples) * u64::from(sps.pic_height_in_luma_samples)
            > max_pixels
        {
            return Err(Error::Unimplemented(
                "picture larger than the configured size limit",
            ));
        }
        if let Some(tiles) = &pps.tiles {
            let (width, height) = sps.pic_size_in_ctbs();
            if !tiles_fit(tiles, width, height) {
                return Err(Error::Invalid(
                    "tile layout does not match the picture size",
                ));
            }
        }
        if sps.separate_colour_plane_flag {
            let units = nals.iter().map(|(escaped, _)| *escaped);
            return decode_colour_planes(base_sets, units, options, ws);
        }
        let (pic, recon_state) = state.get_or_insert_with(|| {
            let mut pic = Picture::from_unset(sps, pps, std::mem::take(&mut ws.pic));
            pic.cancel = ws.cancel.clone();
            // Tiles of 512×512 fit in the cache: moving their lines only costs time.
            let large = u64::from(sps.pic_width_in_luma_samples)
                * u64::from(sps.pic_height_in_luma_samples)
                >= 1 << 20;
            let in_order = (large || cfg!(any(test, fuzzing)))
                && picture_threads(sps, options.max_threads) <= 1
                && !options.skip_loop_filters
                && !options.verify_hash
                && !pps.scc_extension.curr_pic_ref_enabled_flag
                && pps.tiles.is_none();
            let rows = rows_to.take().filter(|_| in_order);
            let rows = rows.map(RowTaker::new);
            let whole = rows.is_none();
            let mut recon_state =
                if allow_u8 && sps.bit_depth_luma == 8 && sps.bit_depth_chroma == 8 {
                    let orig_frame = std::mem::take(&mut ws.recon.frame);
                    let orig_sao = std::mem::take(&mut ws.recon.sao_scratch);
                    ReconState::U8 {
                        recon: Reconstructor::from_unset_8(
                            sps,
                            pps,
                            std::mem::take(&mut ws.frame8),
                            std::mem::take(&mut ws.sao_scratch8),
                            std::mem::take(&mut ws.recon),
                            rows,
                            whole,
                        ),
                        orig_frame,
                        orig_sao,
                    }
                } else {
                    ReconState::U16(Reconstructor::from_unset(
                        sps,
                        pps,
                        std::mem::take(&mut ws.recon),
                        rows,
                        whole,
                    ))
                };
            recon_state.set_cancel(ws.cancel.clone());
            (pic, recon_state)
        });
        if !std::ptr::eq(pic.sps, sps) || !std::ptr::eq(pic.pps, pps) {
            return Err(Error::Invalid(
                "slices of one picture use different parameter sets",
            ));
        }
        recon_state.start_slice(&header);
        let qp = header.slice_qp_y(&sets)?;
        let filter = !options.skip_loop_filters;
        recon_state.set_threads(options.max_threads, filter);
        let rows = (recon_state.threads() > 1)
            .then(|| wavefront::substreams(&header, sps, pps, &escaped[2..]))
            .flatten();
        // A picture whose rows do not decode side by side is decoded in order, which tells what
        // is wrong with it, if anything.
        if rows.is_some_and(|rows| recon_state.decode_rows(&header, qp, &rows, filter)) {
            pic.decoded_ctbs = pic.layout.width * pic.layout.height;
        } else {
            let rbsp = whole();
            let data = &rbsp[header.header_size..];
            recon_state.decode_slice(pic, &header, qp, data)?;
        }
        if !header.dependent_slice_segment_flag {
            previous = Some(header.for_dependent());
        }
    }
    let (pic, recon_state) = state.ok_or(Error::Invalid("no slice in bitstream"))?;
    if !pic.is_complete() {
        return Err(Error::Invalid("picture is incomplete"));
    }
    let sps: &Sps = pic.sps;
    let has_crop = !allow_u8 && sps.conf_win_offsets != [0; 4];
    // Kept for the next picture if small, as grid tiles are; it would only add to the peak
    // memory of a large one.
    let pixels =
        u64::from(sps.pic_width_in_luma_samples) * u64::from(sps.pic_height_in_luma_samples);
    let keep_buffers = pixels <= 1 << 22;
    if keep_buffers {
        ws.pic = pic.into_buffers();
    } else {
        drop(pic);
    }
    match recon_state {
        ReconState::U8 {
            recon,
            orig_frame,
            orig_sao,
        } => {
            let crop = recon.window();
            let (frame8, sao8, buf) =
                recon.finish_into_buffers_8(options.skip_loop_filters, orig_frame, orig_sao);
            ws.frame8 = frame8;
            ws.sao_scratch8 = sao8;
            if keep_buffers {
                ws.recon = buf;
            }
            ws.cancel.check()?;
            let check = check_hash(&hash, options.skip_loop_filters, |h| {
                h.compute_like_8(&ws.frame8)
            })?;
            Ok(DecodeMeta {
                is_u8: true,
                crop,
                has_crop: false,
                check,
            })
        }
        ReconState::U16(recon) => {
            let crop = recon.window();
            ws.recon = recon.finish_into_buffers(options.skip_loop_filters);
            ws.cancel.check()?;
            if !keep_buffers {
                let frame = std::mem::take(&mut ws.recon.frame);
                ws.recon = ReconstructorBuffers::default();
                ws.recon.frame = frame;
            }
            let check = check_hash(&hash, options.skip_loop_filters, |h| {
                h.compute_like(&ws.recon.frame)
            })?;
            if has_crop {
                ws.recon.frame.cropped_into(sps, &mut ws.cropped);
            }
            Ok(DecodeMeta {
                is_u8: false,
                crop,
                has_crop,
                check,
            })
        }
    }
}

/// Decodes a picture whose colour planes are coded apart: the first of a sequence.
fn decode_colour_planes<'n>(
    base_sets: Option<&ParameterSets>,
    units: impl Iterator<Item = &'n [u8]>,
    options: DecodeOptions,
    ws: &mut DecodeWorkspace,
) -> Result<DecodeMeta, Error> {
    let mut slices = 0;
    let picture = units.take_while(|nal| {
        let slice = NalHeader::parse(nal).is_ok_and(|h| h.unit_type.is_slice());
        slices += usize::from(slice);
        !(slice && slices > 1 && nal.get(2).is_some_and(|b| b & 0x80 != 0))
    });
    let mut decoder = SequenceDecoder::new(options);
    decoder.cancel = ws.cancel.clone();
    ws.recon.frame = decoder.decode_units(base_sets, picture)?;
    Ok(DecodeMeta {
        is_u8: false,
        crop: ws.recon.frame.full_window(),
        has_crop: false,
        check: decoder.last_hash_check(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use heifer_isobmff::HeifFile;

    #[test]
    fn workspace_reuse_matches_fresh_decode_across_sizes_and_errors() {
        let base = format!("{}/../../tests/fixtures", env!("CARGO_MANIFEST_DIR"));
        let Ok(grid_bytes) = std::fs::read(format!("{base}/grid.heic")) else {
            return;
        };
        let Ok(alpha_bytes) = std::fs::read(format!("{base}/alpha.heic")) else {
            return;
        };
        let Ok(single_bytes) = std::fs::read(format!("{base}/single_image.heic")) else {
            return;
        };

        let mut streams = Vec::new();
        for (file_bytes, rel) in [(&grid_bytes, b"dimg"), (&alpha_bytes, b"dimg")] {
            let f = HeifFile::parse(file_bytes).unwrap();
            let primary = f.primary_item().unwrap().id;
            if let Ok(bs) = f.hevc_bitstream(primary) {
                streams.push(bs);
            }
            for child in f.referenced_items(primary, rel) {
                if let Ok(bs) = f.hevc_bitstream(*child) {
                    streams.push(bs);
                }
            }
            for aux in f.referencing_items(primary, b"auxl") {
                if let Ok(bs) = f.hevc_bitstream(aux) {
                    streams.push(bs);
                }
            }
        }
        let single = HeifFile::parse(&single_bytes).unwrap();
        streams.push(
            single
                .hevc_bitstream(single.primary_item().unwrap().id)
                .unwrap(),
        );
        assert!(streams.len() >= 3);

        let mut ws = DecodeWorkspace::default();
        let opts = DecodeOptions::new();
        for (idx, stream) in streams.iter().enumerate() {
            let expected = decode_picture(stream, opts).unwrap();
            let (actual, _) = decode_picture_into(stream, opts, &mut ws).unwrap();
            assert_eq!(actual, &expected, "mismatch before error at stream {idx}");
        }

        // A failing decode must leave the workspace usable for subsequent pictures.
        assert!(decode_picture_into(&[0, 0, 0, 1, 0], opts, &mut ws).is_err());
        for (idx, stream) in streams.iter().enumerate().rev() {
            let expected = decode_picture(stream, opts).unwrap();
            let (actual, _) = decode_picture_into(stream, opts, &mut ws).unwrap();
            assert_eq!(actual, &expected, "mismatch after error at stream {idx}");
        }
    }

    fn view_to_frame(view: DecodedFrameView<'_>) -> Frame {
        match view {
            DecodedFrameView::U8(f, crop) => f.to_frame_cropped(crop),
            DecodedFrameView::U16(f, crop) => {
                let mut planes = [Vec::new(), Vec::new(), Vec::new()];
                for c in 0..3 {
                    if crop.widths[c] == 0 {
                        continue;
                    }
                    let src_w = f.widths[c] as usize;
                    let (x0, y0) = (crop.x[c] as usize, crop.y[c] as usize);
                    let (w, h) = (crop.widths[c] as usize, crop.heights[c] as usize);
                    planes[c].reserve(w * h);
                    for y in y0..y0 + h {
                        let row = y * src_w + x0;
                        planes[c].extend_from_slice(&f.planes[c][row..row + w]);
                    }
                }
                Frame {
                    widths: crop.widths,
                    heights: crop.heights,
                    planes,
                    bit_depth: f.bit_depth,
                    chroma_format: f.chroma_format,
                    full_range: f.full_range,
                    matrix_coeffs: f.matrix_coeffs,
                }
            }
        }
    }

    #[test]
    fn view_reuse_matches_fresh_decode_across_8bit_10bit_crop_and_hash() {
        let base = format!("{}/../../tests/fixtures", env!("CARGO_MANIFEST_DIR"));
        let conf = format!("{}/../../tests/conformance", env!("CARGO_MANIFEST_DIR"));
        let mut streams: Vec<(String, Vec<u8>, bool, Option<bool>)> = Vec::new();
        for (path, verify_hash, expect_u8) in [
            (format!("{base}/grid.heic"), false, Some(true)),
            (format!("{base}/alpha.heic"), false, Some(true)),
            (format!("{base}/single_image.heic"), false, Some(true)),
            (
                format!("{base}/real/heif__RGB_10__128x128.heif"),
                false,
                Some(false),
            ),
        ] {
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let f = HeifFile::parse(&bytes).unwrap();
            let primary = f.primary_item().unwrap().id;
            if let Ok(bs) = f.hevc_bitstream(primary) {
                streams.push((path.clone(), bs, verify_hash, expect_u8));
            }
            for child in f.referenced_items(primary, b"dimg") {
                if let Ok(bs) = f.hevc_bitstream(*child) {
                    streams.push((format!("{path}#child={child}"), bs, verify_hash, expect_u8));
                }
            }
        }
        for (dir_name, expect_u8) in [
            ("CONFWIN_A_Sony_1", true),
            ("CCP_8bit_RExt_QCOM_1", true),
            ("DBLK_A_MAIN10_VIXS_4", false),
        ] {
            let dir = std::path::Path::new(&conf).join(dir_name);
            let mut stack = vec![dir];
            while let Some(p) = stack.pop() {
                for f in std::fs::read_dir(&p).into_iter().flatten().flatten() {
                    let path = f.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else if matches!(
                        path.extension().and_then(|e| e.to_str()),
                        Some("bit" | "bin")
                    ) && let Ok(data) = std::fs::read(&path)
                    {
                        streams.push((dir_name.to_string(), data, true, Some(expect_u8)));
                    }
                }
            }
        }
        if streams.is_empty() {
            return;
        }

        let mut ws = DecodeWorkspace::default();
        for (idx, (label, stream, verify_hash, expect_u8)) in streams.iter().enumerate() {
            let opts = DecodeOptions::new().with_verify_hash(*verify_hash);
            let (expected, expected_check) = decode_picture_checked(stream, opts).unwrap();
            let (view, actual_check) = decode_picture_view_into(stream, opts, &mut ws).unwrap();
            assert_eq!(actual_check, expected_check, "{label} #{idx}");
            if let Some(u8_expected) = expect_u8 {
                assert_eq!(
                    matches!(view, DecodedFrameView::U8(_, _)),
                    *u8_expected,
                    "{label} #{idx}"
                );
            }
            if label == "CONFWIN_A_Sony_1" {
                let crop = view.crop();
                assert!(
                    crop.x != [0; 3] || crop.y != [0; 3],
                    "expected non-zero crop window on {label}"
                );
            }
            assert_eq!(view_to_frame(view), expected, "{label} #{idx}");
        }

        // Recovery after a failed decode must keep view workspace valid for mixed 8-bit / 10-bit.
        assert!(decode_picture_view_into(&[0, 0, 0, 1, 0], DecodeOptions::new(), &mut ws).is_err());
        for (idx, (label, stream, verify_hash, _)) in streams.iter().enumerate().rev() {
            let opts = DecodeOptions::new().with_verify_hash(*verify_hash);
            let (expected, expected_check) = decode_picture_checked(stream, opts).unwrap();
            let (view, actual_check) = decode_picture_view_into(stream, opts, &mut ws).unwrap();
            assert_eq!(actual_check, expected_check, "rev {label} #{idx}");
            assert_eq!(view_to_frame(view), expected, "rev {label} #{idx}");
        }
    }

    #[test]
    fn suffix_sei_hash_uses_active_sps_chroma_format() {
        use crate::params::tests::ptl;
        use crate::sei::md5;
        use crate::testutil::BitWriter;

        let path = format!(
            "{}/../../tests/fixtures/single_image.heic",
            env!("CARGO_MANIFEST_DIR")
        );
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let f = HeifFile::parse(&bytes).unwrap();
        let primary = f.primary_item().unwrap().id;
        let base_bs = f.hevc_bitstream(primary).unwrap();
        let opts = DecodeOptions::new().with_verify_hash(false);
        let frame = decode_picture(&base_bs, opts).unwrap();
        assert_eq!(frame.chroma_format, 1);

        // Compute 3-component MD5 matching H.265 §D.3.19 (single_image.heic is uncropped 8-bit 4:2:0).
        let mut hashes: Vec<[u8; 16]> = (0..3)
            .map(|c| {
                let (w, h) = (frame.widths[c] as usize, frame.heights[c] as usize);
                let plane_bytes: Vec<u8> =
                    frame.planes[c][..w * h].iter().map(|&v| v as u8).collect();
                md5(&plane_bytes)
            })
            .collect();

        // Build an unused monochrome SPS (sps_id = 15, chroma_format_idc = 0).
        let mut w = BitWriter::default();
        w.bits(0, 4).bits(0, 3).bit(true);
        ptl(&mut w);
        w.ue(15).ue(0).ue(16).ue(16);
        w.bit(false); // conformance_window_flag
        w.ue(0).ue(0).ue(4); // bit_depth_luma-8, bit_depth_chroma-8, log2_max_poc_lsb-4
        w.bit(true).ue(0).ue(0).ue(0);
        w.ue(0).ue(1).ue(0).ue(1).ue(0).ue(0);
        w.bit(false).bit(false).bit(false).bit(false);
        w.ue(0)
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(false);
        let mono_sps_rbsp = w.finish();

        let append_nal = |dst: &mut Vec<u8>, nal_type: u8, rbsp: &[u8]| {
            dst.extend_from_slice(&[0, 0, 0, 1, nal_type << 1, 1]);
            let mut zeros = 0u8;
            for &b in rbsp {
                if zeros == 2 && b <= 3 {
                    dst.push(3);
                    zeros = 0;
                }
                dst.push(b);
                zeros = if b == 0 { zeros + 1 } else { 0 };
            }
        };

        let make_stream = |comp_hashes: &[[u8; 16]]| {
            let mut s = Vec::new();
            append_nal(&mut s, 33, &mono_sps_rbsp);
            s.extend_from_slice(&base_bs);
            let mut sei_rbsp = vec![132, 1 + 3 * 16, 0];
            for h in comp_hashes {
                sei_rbsp.extend_from_slice(h);
            }
            sei_rbsp.push(0x80);
            append_nal(&mut s, 40, &sei_rbsp);
            s
        };

        let verify_opts = DecodeOptions::new().with_verify_hash(true);
        let (_, check) = decode_picture_checked(&make_stream(&hashes), verify_opts).unwrap();
        assert_eq!(check, HashCheck::Verified("MD5"));

        // Corrupt Cr (component 2): with the old `any(chroma_format_idc == 0)` bug this passed.
        hashes[2][0] ^= 0xFF;
        assert_eq!(
            decode_picture_checked(&make_stream(&hashes), verify_opts),
            Err(Error::HashMismatch("MD5"))
        );
    }
}
