//! Decoding the rows of CTBs of a picture side by side, when it is coded for that
//! (`entropy_coding_sync_enabled_flag`, §9.3.1): each row has its own substream, and starts from
//! the contexts of the row above after two CTBs.
//!
//! Every row is decoded as a small picture of its own, two rows of CTBs high, whose first row
//! holds what intra prediction and the parser read of the row above.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use crate::Error;
use crate::filters::{EdgeMotion, Edges, FilterInfo, SaoRow, sao_row};
use crate::inter::SliceRefs;
use crate::nal::{emulation_prevention_bytes, unescape_rbsp};
use crate::params::{Pps, Sps};
use crate::recon::{PlaneSample, ReconFrame, Reconstructor};
use crate::slice::{SliceHeader, SliceType};
use crate::syntax::{AboveBlocks, PackedContexts, Picture, SaoParams, Sink, decode_ctb_row};

/// The substream of every row of CTBs, if the slice covers the whole picture as a wavefront: parts
/// of `payload`, the NAL unit after its header, with its emulation prevention bytes, which the
/// entry points count.
pub(crate) fn substreams<'d>(
    header: &SliceHeader,
    sps: &Sps,
    pps: &Pps,
    payload: &'d [u8],
) -> Option<Vec<&'d [u8]>> {
    let rows = sps.pic_size_in_ctbs().1 as usize;
    if !pps.entropy_coding_sync_enabled_flag
        || pps.tiles.is_some()
        // These read more than the row above.
        || pps.scc_extension.curr_pic_ref_enabled_flag
        || sps.scc_extension.palette.is_some()
        // Intra prediction then reads which blocks above are inter ones.
        || (header.slice_type != SliceType::I && pps.constrained_intra_pred_flag)
        || header.slice_segment_address != 0
        || rows < 2
        || header.entry_point_offsets.len() != rows - 1
    {
        return None;
    }
    let size = header.header_size;
    let in_header = emulation_prevention_bytes(payload)
        .enumerate()
        .take_while(|&(i, p)| p - i <= size)
        .count();
    let mut start = size + in_header;
    let mut out = Vec::with_capacity(rows);
    for &size in &header.entry_point_offsets {
        let end = start.checked_add(size as usize)?;
        let row = payload.get(start..end)?;
        // The bit that ends a row makes its last byte non-zero. After zeros, the next row could
        // start with an emulation prevention byte, unseen when rows are unescaped apart.
        if row.last().is_none_or(|&b| b == 0) {
            return None;
        }
        out.push(row);
        start = end;
    }
    out.push(payload.get(start..)?);
    Some(out)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a row of CTBs leaves to the one below.
struct Below<T> {
    /// Number of CTBs decoded, and one more once the row is in the picture; whether there will be
    /// no more.
    done: u32,
    closed: bool,
    contexts: Option<PackedContexts>,
    /// The last line of samples of each component.
    lines: [Vec<T>; 3],
    blocks: AboveBlocks,
}

/// A row of CTBs in progress.
struct Row<T> {
    below: Mutex<Below<T>>,
    progress: Condvar,
}

impl<T: PlaneSample> Row<T> {
    fn new(widths: [u32; 3], blocks: AboveBlocks) -> Self {
        Self {
            below: Mutex::new(Below {
                done: 0,
                closed: false,
                contexts: None,
                lines: widths.map(|w| vec![T::default(); w as usize]),
                blocks,
            }),
            progress: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Below<T>> {
        lock(&self.below)
    }

    /// Waits until `count` CTBs are decoded: an error if the row stopped before.
    fn wait(&self, count: u32) -> Result<MutexGuard<'_, Below<T>>, Error> {
        let mut below = self.lock();
        while below.done < count {
            if below.closed {
                return Err(Error::Invalid("the row of CTBs above is damaged"));
            }
            below = self
                .progress
                .wait(below)
                .unwrap_or_else(PoisonError::into_inner);
        }
        Ok(below)
    }
}

/// Closes a row when dropped, however its decoding ended: the row below never waits forever.
struct CloseOnDrop<'r, T: PlaneSample>(&'r Row<T>);

impl<T: PlaneSample> Drop for CloseOnDrop<'_, T> {
    fn drop(&mut self) {
        self.0.lock().closed = true;
        self.0.progress.notify_all();
    }
}

// Pictures decoded by rows on this thread: decoding in order would hide rows that never work.
#[cfg(test)]
thread_local!(pub(crate) static DECODED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

/// The part of the picture that one row of CTBs decodes, and what its filters read once the row
/// below is there.
struct Output<'f, T> {
    planes: [&'f mut [T]; 3],
    /// Empty in I slices.
    motion: &'f mut [EdgeMotion],
    last_units: FilterInfo,
    sao: Vec<SaoParams>,
    /// Empty if the filters change all samples.
    no_filter: Vec<bool>,
    /// The lines of samples above and below the row, before SAO.
    around: [[Vec<T>; 3]; 2],
    /// Number of borders with other rows still to be deblocked: SAO comes after the last.
    borders: usize,
}

/// Decodes a picture from the [`substreams`] of its rows into `picture`, on as many threads as it
/// may use. `refs` describes the reference pictures of a P or B slice. With `filter`, each row goes
/// through the in-loop filters where it was decoded.
///
/// An error leaves `picture` as before, but for its samples: decoding it in order may still work.
pub(crate) fn decode<F>(
    picture: &mut Reconstructor<'_, F>,
    header: &SliceHeader,
    slice_qp_y: i32,
    substreams: &[&[u8]],
    refs: Option<&SliceRefs<'_>>,
    filter: bool,
) -> Result<(), Error>
where
    F: ReconFrame + Default,
    for<'r> Reconstructor<'r, F>: Sink,
{
    picture.grow(u32::MAX);
    let (sps, pps, threads) = (picture.sps, picture.pps, picture.threads);
    let references = picture.references();
    let cancel = &picture.cancel;
    let (frame, info) = (&mut picture.frame, &mut picture.filter_info);
    // Decoding in order tells what is wrong.
    if info.slices.len() != 1 {
        return Err(Error::Invalid("slice segments overlap or leave a gap"));
    }
    if refs.is_some() {
        info.motion.resize(info.w4 * info.h4, EdgeMotion::default());
    }
    let (widths, heights, w4) = (*frame.widths(), *frame.heights(), info.w4);
    let ctbs = sps.pic_size_in_ctbs().0 as usize;
    let ctb = sps.ctb_size() as usize;
    let sh = sps.chroma_subsampling().1 as usize;
    // Lines of each component, and of 4×4 blocks, in a row of CTBs.
    let lines = [ctb, ctb / sh, ctb / sh];
    let blocks = w4 * (ctb / 4);

    let [y, cb, cr] = frame.planes_mut();
    let mut planes = [(y, 0), (cb, 1), (cr, 2)]
        .map(|(p, c)| p.chunks_mut((lines[c] * widths[c] as usize).max(1)));
    let mut motion = info.motion.chunks_mut(blocks);
    let count = substreams.len();
    let outputs: Vec<_> = (0..count)
        .map(|r| {
            Mutex::new(Output {
                planes: planes.each_mut().map(|p| p.next().unwrap_or_default()),
                motion: motion.next().unwrap_or_default(),
                last_units: FilterInfo::default(),
                sao: Vec::new(),
                no_filter: Vec::new(),
                around: Default::default(),
                borders: usize::from(r > 0) + usize::from(r + 1 < count),
            })
        })
        .collect();
    let rows: Vec<Row<F::Sample>> = (0..substreams.len())
        .map(|_| Row::new(widths, AboveBlocks::new(w4, ctbs, refs.is_some())))
        .collect();

    let next = AtomicUsize::new(0);
    let error = Mutex::new(None);
    let work = || {
        let mut row_frame = F::default();
        let mut buffers = Default::default();
        let mut grids = Default::default();
        let mut scratch = Vec::new();
        loop {
            let r = next.fetch_add(1, Ordering::Relaxed);
            let Some(row) = rows.get(r) else { break };
            let _close = CloseOnDrop(row);
            let above = r.checked_sub(1).map(|r| &rows[r]);
            let height = sps.pic_height_in_luma_samples - (r * ctb) as u32;
            let mut row_sps = sps.clone();
            row_sps.pic_height_in_luma_samples = (ctb as u32 + height).min(2 * ctb as u32);

            let mut pic = Picture::from_buffers(&row_sps, pps, std::mem::take(&mut grids));
            // The first row has none above: the slice starts with it.
            pic.set_slice_address(if r == 0 { ctbs as u32 } else { 0 });
            let mut recon = Reconstructor::unfiltered(
                &row_sps,
                pps,
                std::mem::take(&mut row_frame),
                std::mem::take(&mut buffers),
            );
            if r > 0 {
                recon.set_in_order();
            }
            recon.start_slice(header);
            let y_offset = (r as i32 - 1) * ctb as i32;
            recon.set_row_of(&references, y_offset);
            let columns = |c: usize, cx: u32| {
                let size = if c == 0 {
                    ctb
                } else {
                    ctb / sps.chroma_subsampling().0 as usize
                };
                let (start, width) = (cx as usize * size, widths[c] as usize);
                start.min(width)..(start + size).min(width)
            };
            let mut imported = 0;
            let result = cancel.check().and_then(|()| {
                decode_ctb_row(
                    &mut pic,
                    header,
                    slice_qp_y,
                    &unescape_rbsp(substreams[r]),
                    refs,
                    y_offset,
                    r + 1 == rows.len(),
                    &mut recon,
                    |cx, pic, recon| {
                        let Some(above) = above else { return Ok(None) };
                        // Prediction reads as far as the CTB above on the right.
                        let needed = (cx + 2).min(ctbs as u32);
                        let above = above.wait(needed)?;
                        while imported < needed {
                            pic.import_above(imported, &above.blocks);
                            for (c, line) in above.lines.iter().enumerate() {
                                let columns = columns(c, imported);
                                if !columns.is_empty() {
                                    recon.import_above(c, columns.start, &line[columns]);
                                }
                            }
                            imported += 1;
                        }
                        Ok(above.contexts.filter(|_| cx == 0))
                    },
                    |cx, pic, recon, contexts| {
                        let mut below = row.lock();
                        let below = &mut *below;
                        pic.export_above(cx, &mut below.blocks);
                        for (c, line) in below.lines.iter_mut().enumerate() {
                            let columns = columns(c, cx);
                            let last = 2 * lines[c] - 1;
                            let start = last * widths[c] as usize;
                            // The last row may be shorter: none is below it.
                            if let Some(samples) = recon.frame.plane(c).get(start..) {
                                line[columns.clone()].copy_from_slice(&samples[columns]);
                            }
                        }
                        if cx == 1 {
                            below.contexts = Some(*contexts);
                        }
                        below.done = cx + 1;
                        row.progress.notify_all();
                    },
                )
            });
            let result = result.and_then(|()| recon.error.take().map_or(Ok(()), Err));
            if let Err(e) = result {
                *lock(&error) = Some(e);
                next.store(rows.len(), Ordering::Relaxed);
                break;
            }

            if filter {
                // The rows below have their own copy of the samples that they predict from.
                recon.deblock(Edges::SecondRow);
            }
            {
                let out = &mut *lock(&outputs[r]);
                for (c, plane) in out.planes.iter_mut().enumerate() {
                    let start = lines[c] * widths[c] as usize;
                    plane.copy_from_slice(&recon.frame.plane(c)[start..]);
                }
                let done = &recon.filter_info;
                // A row of intra blocks leaves no motion.
                if let Some(motion) = done.motion.get(blocks..) {
                    out.motion.copy_from_slice(motion);
                }
                if filter {
                    out.last_units = done.last_units();
                    out.sao = done.sao[ctbs..].to_vec();
                    if done.no_filter.contains(&true) {
                        out.no_filter = done.no_filter[blocks..].to_vec();
                    }
                }
            }
            row.lock().done = ctbs as u32 + 1;
            row.progress.notify_all();
            if let Some(above) = above.filter(|_| filter)
                && above.wait(ctbs as u32 + 1).is_ok()
            {
                // The border with the row above, four lines on each side.
                let border = |c: usize| {
                    let width = widths[c] as usize;
                    [
                        (lines[c] - 4) * width..lines[c] * width,
                        lines[c] * width..(lines[c] + 4) * width,
                    ]
                };
                let mut guard = lock(&outputs[r - 1]);
                let above = &mut *guard;
                for (c, plane) in above.planes.iter().enumerate() {
                    let [last, _] = border(c);
                    recon.frame.plane_mut(c)[last.clone()].copy_from_slice(&plane[last]);
                }
                recon.filter_info.set_units(blocks - w4, &above.last_units);
                recon.deblock(Edges::Border);
                let mut own_lines: [Vec<F::Sample>; 3] = Default::default();
                for (c, plane) in above.planes.iter_mut().enumerate() {
                    let ([last, first], samples) = (border(c), recon.frame.plane(c));
                    plane[last.clone()].copy_from_slice(&samples[last.clone()]);
                    let width = widths[c] as usize;
                    own_lines[c] = samples[last.end - width..last.end].to_vec();
                    above.around[1][c] = samples[first.start..first.start + width].to_vec();
                }
                drop(guard);
                let mut own = lock(&outputs[r]);
                for (c, plane) in own.planes.iter_mut().enumerate() {
                    let [_, first] = border(c);
                    let from = &recon.frame.plane(c)[first.start..];
                    let count = first.len().min(from.len());
                    plane[..count].copy_from_slice(&from[..count]);
                }
                own.around[0] = own_lines;
                drop(own);
                for r in [r - 1, r] {
                    let out = &mut *lock(&outputs[r]);
                    out.borders -= 1;
                    if out.borders > 0 {
                        continue;
                    }
                    for (c, plane) in out.planes.iter_mut().enumerate() {
                        if out.sao.iter().all(|p| p.type_idx[c] == 0) {
                            continue;
                        }
                        let around = out
                            .around
                            .each_ref()
                            .map(|lines| Some(&lines[c][..]).filter(|line| !line.is_empty()));
                        let of = SaoRow {
                            cy: r as u32,
                            first: 0,
                            params: &out.sao,
                            no_filter: &out.no_filter,
                        };
                        let size = (widths[c], heights[c]);
                        sao_row(
                            plane,
                            around,
                            c,
                            of,
                            size,
                            recon.filter_context(),
                            &mut scratch,
                        );
                    }
                }
            }
            grids = pic.into_buffers();
            (row_frame, buffers) = recon.into_unfiltered();
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads.min(rows.len()) {
            s.spawn(work);
        }
        work();
    });
    drop(outputs);
    if let Some(e) = error.into_inner().unwrap_or_else(PoisonError::into_inner) {
        info.motion.clear();
        return Err(e);
    }
    picture.filtered = filter;
    #[cfg(test)]
    DECODED.with(|n| n.set(n.get() + 1));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::substreams;
    use crate::decoder::parse_base_parameter_sets;
    use crate::nal::{NalUnit, access_units, split_annex_b};
    use crate::slice::SliceHeader;
    use crate::{DecodeOptions, SequenceDecoder};

    /// Seven 1024x512 frames of a test pattern by x265, with P and B pictures, weighted
    /// prediction, and the hash of every picture.
    #[test]
    fn inter_pictures_decode_by_rows() {
        let data = include_bytes!("../tests/data/wavefront.hevc");
        for threads in [1, 4] {
            super::DECODED.set(0);
            let options = DecodeOptions::new()
                .with_verify_hash(true)
                .with_max_threads(threads);
            let mut decoder = SequenceDecoder::new(options);
            for unit in access_units(data) {
                decoder.decode(unit).unwrap();
            }
            let by_rows = super::DECODED.get();
            assert_eq!(by_rows, if threads == 1 { 0 } else { 7 });
        }
    }

    /// The random streams of `tests/generated.rs`, which checks them against the reference software
    /// when decoded in order.
    #[test]
    fn generated_streams_decode_the_same_by_rows() {
        let mut rest: &[u8] = include_bytes!("../tests/data/generated.bin");
        super::DECODED.set(0);
        while let Some((length, tail)) = rest.split_first_chunk() {
            let (stream, tail) = tail[8..].split_at(u32::from_be_bytes(*length) as usize);
            rest = tail;
            let [in_order, by_rows] = [1, 4].map(|threads| {
                let options = DecodeOptions::new().with_max_threads(threads);
                let mut decoder = SequenceDecoder::new(options);
                let units = access_units(stream).into_iter();
                units.map(|u| decoder.decode(u)).collect::<Vec<_>>()
            });
            assert!(in_order.iter().all(Result::is_ok));
            assert!(in_order == by_rows);
        }
        assert_eq!(super::DECODED.get(), 14);
    }

    /// Damaged rows end as they do when decoded in order.
    #[test]
    fn damaged_inter_pictures_end_the_same_way() {
        let data = include_bytes!("../tests/data/wavefront.hevc");
        let decode = |data: &[u8], threads| {
            let mut decoder = SequenceDecoder::new(DecodeOptions::new().with_max_threads(threads));
            let units = access_units(data).into_iter();
            units.map(|u| decoder.decode(u).ok()).collect::<Vec<_>>()
        };
        for at in (200..data.len()).step_by(331) {
            let mut damaged = data.to_vec();
            damaged[at] ^= 0x55;
            assert_eq!(decode(&damaged, 1), decode(&damaged, 4), "byte {at}");
        }
    }

    /// Zero words after the last row (§7.3.2.14) are not part of it.
    #[test]
    fn zero_words_after_the_slice_are_skipped() {
        let mut data = Vec::new();
        for nal in split_annex_b(include_bytes!("../tests/data/wavefront.hevc")) {
            data.extend([0, 0, 1]);
            data.extend(nal);
            if NalUnit::parse(nal).unwrap().header.unit_type.is_slice() {
                data.extend([0, 0, 3, 0, 0, 3]);
            }
        }
        super::DECODED.set(0);
        let options = DecodeOptions::new()
            .with_verify_hash(true)
            .with_max_threads(4);
        let mut decoder = SequenceDecoder::new(options);
        for unit in access_units(&data) {
            decoder.decode(unit).unwrap();
        }
        assert_eq!(super::DECODED.get(), 7);
    }

    #[test]
    fn rows_start_after_the_escaped_header() {
        let data = include_bytes!("../tests/data/wavefront.hevc");
        let units: Vec<Vec<u8>> = split_annex_b(data).map(<[u8]>::to_vec).collect();
        let sets = parse_base_parameter_sets(&units).unwrap();
        let slice = (units.iter().map(|nal| NalUnit::parse(nal).unwrap()))
            .find(|nal| nal.header.unit_type.is_slice())
            .unwrap();
        let mut header = SliceHeader::parse(&slice.rbsp, &slice.header, &sets, None).unwrap();
        let (pps, sps) = sets
            .get(usize::from(header.slice_pic_parameter_set_id))
            .unwrap();

        // Six bytes of header once the two emulation prevention bytes are gone, then rows of one byte.
        let rows = sps.pic_size_in_ctbs().1 as u8;
        let mut payload = vec![0, 0, 3, 1, 0, 0, 3, 1];
        payload.extend(1..=rows);
        header.header_size = 6;
        header.entry_point_offsets = vec![1; usize::from(rows) - 1];
        let expected: Vec<Vec<u8>> = (1..=rows).map(|row| vec![row]).collect();
        assert_eq!(substreams(&header, sps, pps, &payload).unwrap(), expected);

        // As many entry points, but the slice starts inside the first row.
        header.slice_segment_address = 1;
        assert_eq!(substreams(&header, sps, pps, &payload), None);
    }
}
