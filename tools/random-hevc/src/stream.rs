//! Random streams of a few small pictures: random headers, and slice data that the parser of
//! `random-hevc-generator`, the decoder with another arithmetic decoder, draws.

use random_hevc_generator::SequenceDecoder;
use random_hevc_generator::cabac::{WRITER, Writer};
use random_hevc_generator::decoder::DecodeOptions;
use std::collections::BTreeSet;

use crate::bits::{Bits, Random, escape, nal};
use crate::params::{self, Coded, Pps, Sps};

pub struct Stream {
    pub data: Vec<u8>,
    /// The three monochrome streams of colour planes coded apart, or none.
    pub planes: Vec<Vec<u8>>,
    pub pictures: usize,
    /// The settings, to describe a stream that gives wrong samples.
    pub settings: String,
}

const B: u32 = 0;
const P: u32 = 1;
const I: u32 = 2;

/// A picture that the current one keeps.
#[derive(Debug, Clone, Copy)]
struct Reference {
    poc: i32,
    used: bool,
    long_term: bool,
}

/// What is common to the slices of a picture.
struct Picture<'a> {
    sps: &'a Sps,
    pps: &'a Pps,
    pps_id: u32,
    poc: i32,
    idr: bool,
    output: bool,
    temporal_mvp: bool,
    references: Vec<Reference>,
}

/// One of the colour planes coded apart: its `colour_plane_id`, and whether it starts the pictures.
#[derive(Debug, Clone, Copy)]
struct Plane {
    id: u32,
    first: bool,
}

/// The slice segments of a stream, picture by picture.
#[derive(Default)]
struct Slices {
    sets: Vec<u8>,
    pictures: Vec<Vec<Vec<u8>>>,
    settings: String,
}

/// A slice segment: its address in tile scan, and whether it depends on the one before it.
#[derive(Debug, Clone, Copy)]
struct Segment {
    start: u32,
    dependent: bool,
}

/// A stream made from `seed`, with any bit depth if `wide`, and with the tools for screen content if
/// `screen`. It has fewer pictures than planned, or none, when the draw comes to
/// something that no stream may have. `apart`: its colour planes are coded apart.
pub fn stream(seed: u64, wide: bool, screen: bool, apart: bool) -> Stream {
    let whole = |slices: &Slices, count: usize| {
        let pictures = slices.pictures[..count].iter().flatten();
        [
            &slices.sets[..],
            &pictures.flatten().copied().collect::<Vec<u8>>(),
        ]
        .concat()
    };
    if !apart {
        let [slices, _] = slices(seed, wide, screen, None);
        return Stream {
            data: whole(&slices, slices.pictures.len()),
            planes: Vec::new(),
            pictures: slices.pictures.len(),
            settings: slices.settings,
        };
    }
    let first = (seed / 32 % 3) as u32;
    let planes = [0, 1, 2].map(|id| {
        let first = id == first;
        slices(seed, wide, screen, Some(Plane { id, first }))
    });
    let counts = planes.iter().map(|[alone, _]| alone.pictures.len());
    let pictures = counts.min().unwrap_or(0);
    // Slices of the planes come in any order, but that of a plane, and its first slice.
    let mut data = planes[0][1].sets.clone();
    let r = &mut Random::new(seed ^ 1 << 60);
    for picture in 0..pictures {
        let slices = |id: usize| planes[id][1].pictures[picture].iter().peekable();
        let mut left = [0, 1, 2].map(slices);
        let mut id = first as usize;
        while left.iter_mut().any(|slices| slices.peek().is_some()) {
            // The dependent segments, which do not tell their plane, are with their slice.
            if let Some(slice) = left[id].next() {
                data.extend(slice);
            }
            id = r.below(3) as usize;
        }
    }
    Stream {
        data,
        planes: planes
            .iter()
            .map(|[alone, _]| whole(alone, pictures))
            .collect(),
        pictures,
        settings: planes.map(|[alone, _]| alone.settings).join("\n"),
    }
}

/// The slices of a stream, or of one of its colour planes: as a monochrome stream, then as they are
/// among those of the other planes.
fn slices(seed: u64, wide: bool, screen: bool, plane: Option<Plane>) -> [Slices; 2] {
    // What the planes share, and what each has.
    let common = &mut Random::new(seed);
    let r = &mut Random::new(seed ^ u64::from(plane.map_or(1, |plane| plane.id + 1)) << 40);
    let mut made = [const { Vec::new() }; 2];
    let mut settings = String::new();
    let mut sps_and_pps = None;
    let start = common.clone();
    for (coded, sets) in [Coded::Apart, Coded::Alone].into_iter().zip(&mut made) {
        *common = start.clone();
        let (sps, body) = params::sps(common, wide, screen, plane.map(|_| coded));
        *sets = [nal(32, &params::vps()), nal(33, &body)].concat();
        settings = format!("{plane:?}, {sps:?}");
        let mut ppss = Vec::new();
        for id in 0..=common.below(3) {
            let (pps, body) = params::pps(common, &sps, id);
            sets.extend(nal(34, &body));
            settings += &format!("\n{pps:?}");
            ppss.push(pps);
        }
        sps_and_pps = Some((sps, ppss));
    }
    let (sps, ppss) = sps_and_pps.expect("parameter sets were made");
    let [sets_apart, sets] = made;

    let count = if common.percent(40) {
        1
    } else {
        common.below(6) + 2
    };
    let pocs = &[0, 4, 2, 1, 3, 8, 6][..count as usize];
    // The pictures kept, and those that became long-term references.
    let (mut kept, mut long_term) = (Vec::new(), BTreeSet::new());
    let mut decoder = SequenceDecoder::new(DecodeOptions::new());
    let mut pictures = [const { Vec::new() }; 2];
    for &poc in pocs {
        let pps_id = common.below(ppss.len() as u32);
        let pps = &ppss[pps_id as usize];
        let idr = poc == 0;
        let (addresses, segments) = segments(r, &sps, pps);
        let references = if idr {
            Vec::new()
        } else {
            references(common, &sps, &kept, &mut long_term)
        };
        kept = references.iter().map(|reference| reference.poc).collect();
        let picture = Picture {
            sps: &sps,
            pps,
            pps_id,
            poc,
            idr,
            output: !pps.output_flag || common.percent(80),
            temporal_mvp: !idr && sps.temporal_mvp && common.percent(75),
            references,
        };
        // Each header twice: alone, then among those of the other planes.
        let headers: Vec<[Bits; 2]> = segments
            .iter()
            .map(|&segment| {
                loop {
                    let again = &mut r.clone();
                    if let Some(alone) = header(r, &picture, segment, &addresses, None) {
                        let apart = header(again, &picture, segment, &addresses, plane);
                        break [alone, apart.expect("the same draws")];
                    }
                }
            })
            .collect();
        let extensions: Vec<Vec<u8>> = headers
            .iter()
            .map(|_| (0..r.below(4)).map(|_| r.below(256) as u8).collect())
            .collect();
        let end = |i: usize, kind: usize, substreams: &[usize]| {
            end_header(&headers[i][kind], pps, substreams, &extensions[i])
        };

        // The parser gets the headers, and makes the data.
        let unit_type = if idr { 19 } else { 1 };
        let mut unit = if idr { sets.clone() } else { Vec::new() };
        for i in 0..segments.len() {
            unit.extend(nal(unit_type, &[end(i, 0, &[]), vec![0x80]].concat()));
        }
        let starts = segments[1..].iter().map(|segment| segment.start);
        let ends = starts.chain([addresses.len() as u32]).collect();
        WRITER.set(Writer::new(r.0, ends));
        let decoded = decoder.decode(&unit);
        let writer = WRITER.take();
        r.0 = writer.random;
        settings += &format!(
            "\npoc {poc}, pps {pps_id}, {segments:?}, {:?}",
            picture.references
        );
        if decoded.is_err() {
            break;
        }
        let mut slices = [const { Vec::new() }; 2];
        for (i, segment) in writer.segments.iter().enumerate() {
            // The sizes of the substreams count the bytes that prevent start codes.
            let mut start = 0;
            let sizes: Vec<usize> = segment
                .substreams
                .iter()
                .map(|&next| {
                    escape(&segment.bytes[std::mem::replace(&mut start, next)..next]).len()
                })
                .collect();
            for (kind, slices) in slices.iter_mut().enumerate() {
                let bytes = [&end(i, kind, &sizes)[..], &segment.bytes].concat();
                let unit = nal(unit_type, &bytes);
                match slices.last_mut() {
                    Some(slice) if segments[i].dependent => Vec::extend(slice, unit),
                    _ => slices.push(unit),
                }
            }
        }
        for (pictures, slices) in pictures.iter_mut().zip(slices) {
            pictures.push(slices);
        }
        kept.push(poc);
    }
    let [alone, apart] = pictures;
    [(sets, alone), (sets_apart, apart)].map(|(sets, pictures)| Slices {
        sets,
        pictures,
        settings: settings.clone(),
    })
}

/// The addresses of the CTBs in coding order, and the slice segments that share them.
fn segments(r: &mut Random, sps: &Sps, pps: &Pps) -> (Vec<u32>, Vec<Segment>) {
    // Of each CTB: its tile, its row, and whether it starts a row of the tile.
    let (mut addresses, mut places) = (Vec::new(), Vec::new());
    let mut top = 0;
    for (i, height) in pps.tile_rows.iter().enumerate() {
        let mut left = 0;
        for (j, width) in pps.tile_columns.iter().enumerate() {
            for y in top..top + height {
                for x in left..left + width {
                    addresses.push(y * sps.columns + x);
                    places.push(((i, j), y, x == left));
                }
            }
            left += width;
        }
        top += height;
    }
    let mut segments = vec![Segment {
        start: 0,
        dependent: false,
    }];
    let several = r.percent(50);
    // Either every slice is inside of a tile, or every slice has whole tiles.
    let inside = r.percent(50);
    let (mut slice, mut segment) = (0, 0);
    for i in 1..places.len() {
        if !several {
            break;
        }
        let new_tile = places[i].0 != places[i - 1].0;
        let new_row = new_tile || places[i].1 != places[i - 1].1;
        // With wavefronts, what starts inside of a row ends with it.
        let ends_with_row = |start: usize| pps.wavefronts && new_row && !places[start].2;
        let slice_ends = (pps.tiles && inside && new_tile) || ends_with_row(slice);
        let may_end = !pps.tiles || new_tile || inside;
        if slice_ends || ends_with_row(segment) || (may_end && r.percent(25)) {
            let dependent = pps.dependent_segments && !slice_ends && r.percent(50);
            segments.push(Segment {
                start: i as u32,
                dependent,
            });
            segment = i;
            if !dependent {
                slice = i;
            }
        }
    }
    (addresses, segments)
}

/// Which of the pictures `kept` so far stay, and how.
fn references(
    r: &mut Random,
    sps: &Sps,
    kept: &[i32],
    long_term: &mut BTreeSet<i32>,
) -> Vec<Reference> {
    let mut pocs: Vec<i32> = kept.iter().copied().filter(|_| r.percent(75)).collect();
    if pocs.is_empty() {
        pocs.extend(kept.last());
    }
    let mut references: Vec<Reference> = pocs
        .into_iter()
        .map(|poc| {
            // A long-term reference stays one.
            if sps.long_term && r.percent(30) {
                long_term.insert(poc);
            }
            Reference {
                poc,
                used: r.percent(80),
                long_term: long_term.contains(&poc),
            }
        })
        .collect();
    if references.iter().all(|reference| !reference.used) {
        references[0].used = true;
    }
    references
}

/// `slice_segment_header` up to the entry points, of a slice of `plane` if the colour planes are coded
/// apart. `None`: the draw is not valid.
fn header(
    r: &mut Random,
    picture: &Picture<'_>,
    segment: Segment,
    addresses: &[u32],
    plane: Option<Plane>,
) -> Option<Bits> {
    let Picture { sps, pps, .. } = *picture;
    let mut b = Bits::default();
    let first = segment.start == 0 && plane.is_none_or(|plane| plane.first);
    b.flag(first);
    if picture.idr {
        b.flag(false); // no_output_of_prior_pics_flag
    }
    b.ue(picture.pps_id);
    if !first {
        if pps.dependent_segments {
            b.flag(segment.dependent);
        }
        let last = addresses.len() as u32 - 1;
        b.u(32 - last.leading_zeros(), addresses[segment.start as usize]);
    }
    if segment.dependent {
        return Some(b);
    }
    b.u(pps.extra_bits, 0);
    let kind = if picture.idr && !pps.own_reference {
        I
    } else {
        r.one_of(&[B, B, B, P, P, I])
    };
    b.ue(kind);
    if pps.output_flag {
        b.flag(picture.output);
    }
    if let Some(plane) = plane {
        b.u(2, plane.id);
    }
    if !picture.idr {
        b.u(8, picture.poc as u32 & 255);
        reference_sets(&mut b, picture);
        if sps.temporal_mvp {
            b.flag(picture.temporal_mvp);
        }
    }
    let (mut sao_luma, mut sao_chroma) = (false, false);
    if sps.sao {
        sao_luma = b.flag(r.percent(75));
        sao_chroma = sps.chroma_format != 0 && b.flag(r.percent(75));
    }
    if kind != I {
        inter(&mut b, r, picture, kind)?;
    }
    let qp = if r.percent(60) {
        r.between(15, 40)
    } else {
        r.between(-6 * (sps.bits_luma as i32 - 8), 51)
    };
    b.se(qp - 26 - pps.init_qp);
    if pps.slice_chroma_qp {
        // Together with the offset of the PPS, from -12 to 12.
        for offset in pps.chroma_qp {
            b.se(r.between((-12 - offset).max(-12), (12 - offset).min(12)));
        }
    }
    if let Some(offsets) = pps.transform_qp {
        for offset in offsets {
            b.se(r.between((-12 - offset).max(-12), (12 - offset).min(12)));
        }
    }
    if pps.chroma_qp_offset_lists {
        b.flag(r.percent(70)); // cu_chroma_qp_offset_enabled_flag
    }
    let mut deblocking_off = pps.deblocking_off;
    if pps.deblocking_override && b.flag(r.percent(50)) {
        deblocking_off = b.flag(r.percent(30));
        if !deblocking_off {
            b.se(r.between(-6, 6));
            b.se(r.between(-6, 6));
        }
    }
    if pps.filter_across_slices && (sao_luma || sao_chroma || !deblocking_off) {
        b.flag(r.percent(50));
    }
    Some(b)
}

/// The short-term reference picture set, then the long-term one.
fn reference_sets(b: &mut Bits, picture: &Picture<'_>) {
    b.flag(false); // short_term_ref_pic_set_sps_flag
    let short = |after: bool| {
        let mut list: Vec<Reference> = picture.references.clone();
        list.retain(|v| !v.long_term && (v.poc > picture.poc) == after);
        list.sort_by_key(|v| v.poc.abs_diff(picture.poc));
        list
    };
    let lists = [short(false), short(true)];
    for list in &lists {
        b.ue(list.len() as u32);
    }
    for list in &lists {
        let mut last = picture.poc;
        for reference in list {
            b.ue(last.abs_diff(reference.poc) - 1);
            b.flag(reference.used);
            last = reference.poc;
        }
    }
    if picture.sps.long_term {
        let long: Vec<_> = picture.references.iter().filter(|v| v.long_term).collect();
        b.ue(long.len() as u32);
        for reference in long {
            b.u(8, reference.poc as u32 & 255);
            b.flag(reference.used);
            b.flag(false); // delta_poc_msb_present_flag
        }
    }
}

/// What only P and B slices have.
fn inter(b: &mut Bits, r: &mut Random, picture: &Picture<'_>, kind: u32) -> Option<()> {
    let Picture { sps, pps, .. } = *picture;
    let lists = if kind == B { 2 } else { 1 };
    let mut active = pps.refs.map(|n| n + 1);
    if b.flag(r.percent(50)) {
        for n in &mut active[..lists] {
            *n = r.below(5) + 1;
            b.ue(*n - 1);
        }
    }
    // The current picture comes last.
    let others = picture.references.iter().filter(|v| v.used).count() as u32;
    let used = others + u32::from(pps.own_reference);
    // Whether each entry of the lists is the current picture.
    let mut own = [const { Vec::new() }; 2];
    for (list, &n) in active[..lists].iter().enumerate() {
        let places: Vec<u32> = if pps.list_modification && used > 1 && b.flag(r.percent(60)) {
            let mut place = || {
                let place = r.below(used);
                b.u(32 - (used - 1).leading_zeros(), place);
                place
            };
            (0..n).map(|_| place()).collect()
        } else {
            let last = |i| pps.own_reference && list == 0 && used > n && i + 1 == n;
            (0..n)
                .map(|i| if last(i) { used - 1 } else { i % used })
                .collect()
        };
        own[list] = places.iter().map(|&place| place == others).collect();
    }
    if kind == B {
        b.flag(r.percent(40)); // mvd_l1_zero_flag
    }
    if pps.cabac_init {
        b.flag(r.percent(50));
    }
    if picture.temporal_mvp {
        let from_l0 = kind == P || b.flag(r.percent(50));
        let own = &own[usize::from(!from_l0)];
        let collocated = r.below(own.len() as u32);
        if own.len() > 1 {
            b.ue(collocated);
        }
        if own[collocated as usize] {
            return None;
        }
    }
    if if kind == B {
        pps.weighted_bi
    } else {
        pps.weighted
    } {
        weights(b, r, sps, &own[..lists]);
    }
    b.ue(r.below(5)); // five_minus_max_num_merge_cand
    if sps
        .screen
        .is_some_and(|screen| screen.vector_resolution == 2)
    {
        b.flag(r.percent(50)); // use_integer_mv_flag
    }
    Some(())
}

/// `pred_weight_table`. `own`: whether each entry of the lists is the current picture, which has no
/// weights.
fn weights(b: &mut Bits, r: &mut Random, sps: &Sps, own: &[Vec<bool>]) {
    let colour = sps.chroma_format != 0;
    let denominator = r.below(8);
    b.ue(denominator);
    if colour {
        b.se(r.below(8) as i32 - denominator as i32);
    }
    let half = |bits: u32| {
        if sps.high_precision_offsets {
            1 << (bits - 1)
        } else {
            128
        }
    };
    let (luma, chroma) = (half(sps.bits_luma), half(sps.bits_chroma));
    // A slice has 24 weights at most.
    let mut left = 24;
    for own in own {
        let mut flags = |b: &mut Bits, r: &mut Random, cost: u32| -> Vec<bool> {
            own.iter()
                .map(|own| {
                    if *own {
                        return false;
                    }
                    let present = b.flag(left >= cost && r.percent(60));
                    left -= if present { cost } else { 0 };
                    present
                })
                .collect()
        };
        let has_luma = flags(b, r, 1);
        let has_chroma = if colour {
            flags(b, r, 2)
        } else {
            vec![false; own.len()]
        };
        for (has_luma, has_chroma) in has_luma.into_iter().zip(has_chroma) {
            if has_luma {
                b.se(r.between(-128, 127));
                b.se(r.between(-luma, luma - 1));
            }
            if has_chroma {
                for _ in 0..2 {
                    b.se(r.between(-128, 127));
                    b.se(r.between(-4 * chroma, 4 * chroma - 1));
                }
            }
        }
    }
}

/// The header with its entry points, for substreams of these sizes but the last.
fn end_header(header: &Bits, pps: &Pps, sizes: &[usize], extension: &[u8]) -> Vec<u8> {
    let mut b = header.clone();
    if pps.tiles || pps.wavefronts {
        b.ue(sizes.len() as u32);
        if let Some(&largest) = sizes.iter().max() {
            let bits = (usize::BITS - (largest - 1).leading_zeros()).max(1);
            b.ue(bits - 1);
            for &size in sizes {
                b.u(bits, size as u32 - 1);
            }
        }
    }
    if pps.header_extension {
        b.ue(extension.len() as u32);
        for &byte in extension {
            b.u(8, byte.into());
        }
    }
    b.end();
    b.bytes
}
