//! Sample adaptive offset (H.265 §8.7.3): choice of the offsets of each CTB.
//!
//! SAO corrects the deblocked picture with offsets per CTB and component: per band of sample
//! values (band offset), or per local shape along one direction (edge offset). The encoder
//! measures, on the picture as the decoder reconstructs it before SAO, the error of the samples
//! of each band and each edge category, and keeps the choice of lowest rate-distortion cost.

use heifer_hevc_dec::recon::Frame;
use heifer_hevc_dec::syntax::SaoParams;

/// Error statistics of one CTB component: count and sum of (source − reconstruction) of the
/// samples of each band (32) and of each edge category (4 classes × 4 categories).
pub(crate) struct Stats {
    band: [(i64, i64); 32],
    edge: [[(i64, i64); 4]; 4],
}

impl Stats {
    pub(crate) const EMPTY: Self = Self {
        band: [(0, 0); 32],
        edge: [[(0, 0); 4]; 4],
    };
}

/// Count (upper half) and sum of the errors (lower half) of the samples of each shape: the edge
/// indices of the four classes, 0 to 4 each, as the digits of a number. Neighbours, which often
/// have the same shape, go to different tables: no sum waits for the previous one.
type Shapes = [[i64; 625]; 4];

/// Adds a row of samples (at most 64) to `shapes`. `rows` hold the row above, the row itself and
/// the row below, with one more sample at each end.
fn add_shapes<T: Copy + Into<i32>>(rows: [&[u16]; 3], src: &[T], shapes: &mut Shapes) {
    let n = src.len();
    let [up, row, down] = rows.map(|r| &r[..n + 2]);
    let samples = &row[1..=n];
    let mut index = [0i16; 64];
    for (a, b) in [
        (&row[..n], &row[2..]),
        (&up[1..=n], &down[1..=n]),
        (&up[..n], &down[2..]),
        (&up[2..], &down[..n]),
    ] {
        for (((i, v), a), b) in index.iter_mut().zip(samples).zip(a).zip(b) {
            let signs = i16::from(v > a) - i16::from(v < a) + i16::from(v > b) - i16::from(v < b);
            *i = *i * 5 + 2 + signs;
        }
    }
    for (x, ((&i, &s), &v)) in index.iter().zip(src).zip(samples).enumerate() {
        shapes[x % 4][i as usize] += (1 << 32) + i64::from(s.into() - i32::from(v));
    }
}

/// The count and the sum of the errors packed in an entry of [`Shapes`].
fn unpack(packed: i64) -> (i64, i64) {
    let sum = i64::from(packed as i32);
    ((packed - sum) >> 32, sum)
}

/// Gathers the statistics of the CTB area (`x0`, `y0`, `w`, `h`) of a component.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stats<T: Copy + Into<i32>>(
    rec: &[u16],
    rec_stride: usize,
    src: &[T],
    src_stride: usize,
    (pw, ph): (usize, usize),
    (x0, y0, w, h): (usize, usize, usize, usize),
    bit_depth: u8,
) -> Stats {
    let mut s = Stats::EMPTY;
    let shift = bit_depth - 5;
    // edgeIdx 0, 1, 2, 3, 4 → categories 0, 1, none (4, ignored), 2, 3 (§8.7.3.2).
    const CATEGORY: [usize; 5] = [0, 1, 4, 2, 3];
    let mut edge = [[(0i64, 0i64); 5]; 4];
    let mut shapes = [[0i64; 625]; 4];
    let mut bands = [[0i64; 32]; 4]; // packed and split like the shapes
    for y in y0..y0 + h {
        // Samples whose neighbours in every direction exist take the fast path.
        let inner = if y > 0 && y + 1 < ph {
            x0.max(1)..(x0 + w).min(pw - 1)
        } else {
            x0..x0
        };
        if !inner.is_empty() {
            let at = y * rec_stride + inner.start;
            let rows =
                [at - rec_stride, at, at + rec_stride].map(|i| &rec[i - 1..][..inner.len() + 2]);
            let src = &src[y * src_stride + inner.start..][..inner.len()];
            add_shapes(rows, src, &mut shapes);
        }
        let line = &rec[y * rec_stride + x0..][..w];
        let wanted = &src[y * src_stride + x0..][..w];
        for (x, (&v, &s)) in line.iter().zip(wanted).enumerate() {
            let err = i64::from(s.into() - i32::from(v));
            bands[x % 4][usize::from(v >> shift) & 31] += (1 << 32) + err;
        }
        for x in (x0..inner.start).chain(inner.end..x0 + w) {
            let at = |x: usize, y: usize| i32::from(rec[y * rec_stride + x]);
            let v = at(x, y);
            let err = i64::from(src[y * src_stride + x].into() - v);
            for (class, (dx, dy)) in [(1i32, 0i32), (0, 1), (1, 1), (-1, 1)]
                .into_iter()
                .enumerate()
            {
                let (ax, ay) = (x as i32 - dx, y as i32 - dy);
                let (bx, by) = (x as i32 + dx, y as i32 + dy);
                if ax < 0 || ay < 0 || bx < 0 || by < 0 {
                    continue;
                }
                let (ax, ay, bx, by) = (ax as usize, ay as usize, bx as usize, by as usize);
                if ax >= pw || ay >= ph || bx >= pw || by >= ph {
                    continue;
                }
                let idx = (2 + (v - at(ax, ay)).signum() + (v - at(bx, by)).signum()) as usize;
                let e = &mut edge[class][CATEGORY[idx]];
                e.0 += 1;
                e.1 += err;
            }
        }
    }
    for (band, total) in s.band.iter_mut().enumerate() {
        *total = unpack(bands.iter().map(|b| b[band]).sum());
    }
    let [mut all, b, c, d] = shapes;
    for (((all, b), c), d) in all.iter_mut().zip(&b).zip(&c).zip(&d) {
        *all += b + c + d;
    }
    // Each class has a digit: its categories are fifths, then added up for the next digit.
    let mut n = all.len();
    for edge in &mut edge {
        n /= 5;
        for (fifth, category) in all.chunks_exact(n).zip(CATEGORY) {
            let (count, sum) = unpack(fifth.iter().sum());
            edge[category].0 += count;
            edge[category].1 += sum;
        }
        let (first, others) = all.split_at_mut(n);
        for fifth in others.chunks_exact(n).take(4) {
            for (total, v) in first.iter_mut().zip(fifth) {
                *total += v;
            }
        }
    }
    for (out, all) in s.edge.iter_mut().zip(&edge) {
        out.copy_from_slice(&all[..4]);
    }
    s
}

/// Change of the squared error of `n` samples whose errors sum to `e` when `o` is added.
fn delta(n: i64, e: i64, o: i64) -> f64 {
    (n * o * o - 2 * o * e) as f64
}

/// Bits of `sao_offset_abs` (truncated unary, maximum `max`).
fn offset_bits(abs: i64, max: i64) -> f64 {
    (abs + i64::from(abs < max)) as f64
}

/// Best offset for samples of statistics (`n`, `e`) within `range`, with `sign_bit` when the
/// sign is coded (band offset). Returns (offset, cost change including its bits · λ).
fn best_offset(n: i64, e: i64, range: (i64, i64), sign_bit: bool, lambda: f64) -> (i64, f64) {
    let max = range.1.max(-range.0);
    let mut best = (0, lambda * offset_bits(0, max));
    if n == 0 {
        return best;
    }
    let target = ((e as f64) / (n as f64)).round() as i64;
    let target = target.clamp(range.0, range.1);
    // From the unbiased offset towards zero: a smaller offset can cost fewer bits.
    let step = -target.signum();
    let mut o = target;
    while o != 0 {
        let bits = offset_bits(o.abs(), max) + f64::from(u8::from(sign_bit));
        let cost = delta(n, e, o) + lambda * bits;
        if cost < best.1 {
            best = (o, cost);
        }
        o += step;
    }
    best
}

/// One component's choice: type (0 off, 1 band, 2 edge), offsets, band position or class, and
/// its cost (distortion change + λ · bits, excluding the type bits).
#[derive(Clone, Copy)]
struct Choice {
    type_idx: u8,
    offsets: [i16; 4],
    band: u8,
    class: u8,
    cost: f64,
}

const OFF: Choice = Choice {
    type_idx: 0,
    offsets: [0; 4],
    band: 0,
    class: 0,
    cost: 0.0,
};

fn band_choice(s: &Stats, lambda: f64, max: i64) -> Choice {
    let mut best = OFF;
    best.cost = f64::MAX;
    for start in 0..32 {
        let mut offsets = [0i16; 4];
        let mut cost = lambda * 5.0; // sao_band_position
        for (k, offset) in offsets.iter_mut().enumerate() {
            let (n, e) = s.band[(start + k) % 32];
            let (o, c) = best_offset(n, e, (-max, max), true, lambda);
            *offset = o as i16;
            cost += c;
        }
        if cost < best.cost {
            best = Choice {
                type_idx: 1,
                offsets,
                band: start as u8,
                class: 0,
                cost,
            };
        }
    }
    best
}

fn edge_choice(s: &Stats, class: usize, lambda: f64, class_bits: bool, max: i64) -> Choice {
    let mut offsets = [0i16; 4];
    let mut cost = if class_bits { lambda * 2.0 } else { 0.0 }; // sao_eo_class
    for (k, o_out) in offsets.iter_mut().enumerate() {
        let (n, e) = s.edge[class][k];
        let range = if k < 2 { (0, max) } else { (-max, 0) };
        let (o, c) = best_offset(n, e, range, false, lambda);
        *o_out = o as i16;
        cost += c;
    }
    Choice {
        type_idx: 2,
        offsets,
        band: 0,
        class: class as u8,
        cost,
    }
}

/// Cost change of applying `params` (of a neighbouring CTB) to component `c` of this CTB.
fn apply_cost(s: &Stats, params: &SaoParams, c: usize) -> f64 {
    let o = params.offsets[c];
    match params.type_idx[c] {
        1 => (0..4)
            .map(|k| {
                let (n, e) = s.band[(usize::from(params.band_position[c]) + k) % 32];
                delta(n, e, i64::from(o[k]))
            })
            .sum(),
        2 => (0..4)
            .map(|k| {
                let (n, e) = s.edge[usize::from(params.eo_class[c])][k];
                delta(n, e, i64::from(o[k]))
            })
            .sum(),
        _ => 0.0,
    }
}

/// The SAO decision of one CTB: its parameters, or a merge with the CTB on the left or above.
#[derive(Debug, Clone, Copy)]
pub(crate) enum CtbSao {
    MergeLeft,
    MergeUp,
    Own(SaoParams),
}

/// Chooses the SAO parameters of a CTB from the statistics of its components and the parameters of
/// the CTBs on the left and above.
pub(crate) fn choose(
    all: &[Stats],
    left: Option<SaoParams>,
    up: Option<SaoParams>,
    lambda: f64,
    bit_depth: u8,
) -> (CtbSao, SaoParams) {
    // Largest offset: (1 << (min(bit depth, 10) − 5)) − 1.
    let max = (1i64 << (bit_depth.min(10) - 5)) - 1;
    // Own parameters: luma alone; Cb and Cr share the type and the edge class.
    let mut p = SaoParams::default();
    let type_bits = |t: u8| if t == 0 { 1.0 } else { 2.0 };
    let mut cost = 0.0;
    {
        let s = &all[0];
        let mut best = OFF;
        best.cost = lambda * type_bits(0);
        let band = band_choice(s, lambda, max);
        if band.cost + lambda * type_bits(1) < best.cost {
            best = Choice {
                cost: band.cost + lambda * type_bits(1),
                ..band
            };
        }
        for class in 0..4 {
            let e = edge_choice(s, class, lambda, true, max);
            if e.cost + lambda * type_bits(2) < best.cost {
                best = Choice {
                    cost: e.cost + lambda * type_bits(2),
                    ..e
                };
            }
        }
        p.type_idx[0] = best.type_idx;
        p.offsets[0] = best.offsets;
        p.band_position[0] = best.band;
        p.eo_class[0] = best.class;
        cost += best.cost;
    }
    if all.len() > 1 {
        let (sb, sr) = (&all[1], &all[2]);
        let mut best = (lambda * type_bits(0), OFF, OFF);
        let (bb, br) = (band_choice(sb, lambda, max), band_choice(sr, lambda, max));
        let c = bb.cost + br.cost + lambda * type_bits(1);
        if c < best.0 {
            best = (c, bb, br);
        }
        for class in 0..4 {
            let (eb, er) = (
                edge_choice(sb, class, lambda, true, max),
                edge_choice(sr, class, lambda, false, max),
            );
            let c = eb.cost + er.cost + lambda * type_bits(2);
            if c < best.0 {
                best = (c, eb, er);
            }
        }
        for (k, choice) in [(1, best.1), (2, best.2)] {
            p.type_idx[k] = choice.type_idx;
            p.offsets[k] = choice.offsets;
            p.band_position[k] = choice.band;
            p.eo_class[k] = best.1.class;
        }
        cost += best.0;
    }

    // Merging costs one bin and applies the neighbour's parameters.
    let merge_cost = |params: &SaoParams| -> f64 {
        (0..all.len())
            .map(|c| apply_cost(&all[c], params, c))
            .sum::<f64>()
            + lambda
    };
    let mut decision = (
        CtbSao::Own(p),
        p,
        cost + lambda * f64::from(u8::from(left.is_some()) + u8::from(up.is_some())),
    );
    if let Some(left) = left {
        let c = merge_cost(&left);
        if c < decision.2 {
            decision = (CtbSao::MergeLeft, left, c);
        }
    }
    if let Some(up) = up {
        let c = merge_cost(&up) + lambda * f64::from(u8::from(left.is_some()));
        if c < decision.2 {
            decision = (CtbSao::MergeUp, up, c);
        }
    }
    (decision.0, decision.1)
}

/// Chooses the SAO parameters of every CTB of a picture, from the picture reconstructed
/// before SAO (`rec`, cropped to `width`×`height`) and the source planes (`src[c]`, of width
/// `src_widths[c]`). Returns them in raster order, with the parameters each one ends up with.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decide(
    rec: &Frame,
    src: [&[i32]; 3],
    src_widths: [usize; 3],
    chroma: bool,
    ctb: usize,
    bit_depth: u8,
    lambda: f64,
    threads: usize,
) -> Vec<(CtbSao, SaoParams)> {
    let (w, h) = (rec.widths[0] as usize, rec.heights[0] as usize);
    let (cols, rows) = (w.div_ceil(ctb), h.div_ceil(ctb));
    let comps = if chroma { 3 } else { 1 };
    let mut out: Vec<(CtbSao, SaoParams)> = Vec::with_capacity(cols * rows);
    let gathered = crate::fast::for_rows(
        rows,
        threads,
        || (),
        |cy, ()| {
            let ctb_stats = |cx: usize| -> Vec<Stats> {
                (0..comps)
                    .map(|c| {
                        let (sw, sh) = match (c, rec.chroma_format) {
                            (0, _) => (1, 1),
                            (_, 1) => (2, 2),
                            (_, 2) => (2, 1),
                            _ => (1, 1),
                        };
                        let (pw, ph) = (rec.widths[c] as usize, rec.heights[c] as usize);
                        let (x0, y0) = (cx * ctb / sw, cy * ctb / sh);
                        let (bw, bh) = ((ctb / sw).min(pw - x0), (ctb / sh).min(ph - y0));
                        stats(
                            &rec.planes[c],
                            pw,
                            src[c],
                            src_widths[c],
                            (pw, ph),
                            (x0, y0, bw, bh),
                            bit_depth,
                        )
                    })
                    .collect()
            };
            (0..cols).map(ctb_stats).collect::<Vec<_>>()
        },
    );
    for (cy, row) in gathered.iter().enumerate() {
        for (cx, all) in row.iter().enumerate() {
            let left = (cx > 0).then(|| out[out.len() - 1].1);
            let up = (cy > 0).then(|| out[out.len() - cols].1);
            out.push(choose(all, left, up, lambda, bit_depth));
        }
    }
    out
}

/// Writes `sao()` (§7.3.8.3) of one CTB, the mirror of the decoder's parsing: `code` gets each bin
/// with its context, or a value and its number of bypass bins.
pub(crate) fn write(
    code: &mut impl FnMut(Option<usize>, u32, u32),
    decision: &CtbSao,
    (left_ok, up_ok): (bool, bool),
    chroma: bool,
    bit_depth: u8,
) {
    use heifer_hevc_dec::contexts::ctx as c;
    if left_ok {
        let merge = matches!(decision, CtbSao::MergeLeft);
        code(Some(c::SAO_MERGE_FLAG), u32::from(merge), 1);
        if merge {
            return;
        }
    }
    if up_ok {
        let merge = matches!(decision, CtbSao::MergeUp);
        code(Some(c::SAO_MERGE_FLAG), u32::from(merge), 1);
        if merge {
            return;
        }
    }
    let CtbSao::Own(p) = decision else {
        unreachable!("merges are coded above");
    };
    let max = (1u32 << (bit_depth.min(10) - 5)) - 1;
    for comp in 0..if chroma { 3 } else { 1 } {
        let t = p.type_idx[comp];
        if comp < 2 {
            code(Some(c::SAO_TYPE_IDX), u32::from(t != 0), 1);
            if t != 0 {
                code(None, u32::from(t == 2), 1);
            }
        }
        if t == 0 {
            continue;
        }
        for &o in &p.offsets[comp] {
            let a = u32::from(o.unsigned_abs());
            for _ in 0..a {
                code(None, 1, 1);
            }
            if a < max {
                code(None, 0, 1);
            }
        }
        if t == 1 {
            for &o in &p.offsets[comp] {
                if o != 0 {
                    code(None, u32::from(o < 0), 1);
                }
            }
            code(None, u32::from(p.band_position[comp]), 5);
        } else if comp < 2 {
            code(None, u32::from(p.eo_class[comp]), 2);
        }
    }
}
