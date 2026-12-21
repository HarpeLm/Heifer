//! Loop filters (RFC 6386 §15), on 16 pixels of an edge at a time.
//!
//! A line of pixels along an edge is a `[u8; 16]`: a row for horizontal edges, a transposed column
//! for vertical ones, and the U and V halves together for chroma. Loops over them vectorize.

use super::header::FilterStrength;

/// 16 pixels along an edge.
type Line = [u8; 16];

/// Thresholds of an edge.
#[derive(Clone, Copy)]
struct Edge {
    limit: u8,
    interior: u8,
    high_variance: u8,
}

impl Edge {
    fn outer(s: FilterStrength) -> Self {
        Self {
            limit: s.limit + 4,
            ..Self::inner(s)
        }
    }

    fn inner(s: FilterStrength) -> Self {
        Self {
            limit: s.limit,
            interior: s.interior,
            high_variance: s.high_variance,
        }
    }
}

/// The three planes of a row of macroblocks, each with room for the 4 pixels before a macroblock
/// in both directions.
pub(super) struct RowPixels<'p> {
    pub(super) luma: &'p mut [u8],
    pub(super) chroma: [&'p mut [u8]; 2],
    pub(super) luma_stride: usize,
    pub(super) chroma_stride: usize,
}

/// Which outer edges of a macroblock are inside the picture, and whether its inner edges are
/// filtered.
#[derive(Clone, Copy)]
pub(super) struct Edges {
    pub(super) left: bool,
    pub(super) top: bool,
    pub(super) inside: bool,
}

/// Filters the macroblock whose top left pixels are at `luma_pos` and `chroma_pos`.
pub(super) fn macroblock(
    px: &mut RowPixels<'_>,
    luma_pos: usize,
    chroma_pos: usize,
    simple: bool,
    strength: FilterStrength,
    edges: Edges,
) {
    if strength.limit == 0 {
        return;
    }
    let (outer, inner) = (Edge::outer(strength), Edge::inner(strength));
    let stride = px.luma_stride;
    if edges.left || edges.inside {
        // The vertical edges, on the transposed block: 4 columns of the previous macroblock and
        // 12 of this one, then its last 4 columns.
        let mut lines = load_columns(px.luma, luma_pos - 4, stride);
        let mut last = [[0; 16]; 4];
        if edges.inside {
            last = load_last_columns(px.luma, luma_pos + 12, stride);
        }
        filter_lines(
            &mut lines,
            &mut last,
            simple,
            outer,
            inner,
            edges.left,
            edges.inside,
        );
        store_columns(px.luma, luma_pos - 4, stride, &lines);
        if edges.inside {
            store_last_columns(px.luma, luma_pos + 12, stride, &last);
        }
    }
    if edges.top || edges.inside {
        let row = |y: usize| luma_pos + y * stride - 4 * stride;
        let mut lines: [Line; 16] = std::array::from_fn(|y| *line(px.luma, row(y)));
        let mut last: [Line; 4] = std::array::from_fn(|y| *line(px.luma, row(16 + y)));
        filter_lines(
            &mut lines,
            &mut last,
            simple,
            outer,
            inner,
            edges.top,
            edges.inside,
        );
        for (y, v) in lines.iter().chain(&last).enumerate() {
            *line_mut(px.luma, row(y)) = *v;
        }
    }
    if simple {
        return;
    }

    let stride = px.chroma_stride;
    if edges.left || edges.inside {
        let [u, v] = &mut px.chroma;
        let mut lines = load_chroma_columns(u, v, chroma_pos - 4, stride);
        filter_chroma(&mut lines, outer, inner, edges.left, edges.inside);
        store_chroma_columns(u, v, chroma_pos - 4, stride, &lines);
    }
    if edges.top || edges.inside {
        let row = |y: usize| chroma_pos + y * stride - 4 * stride;
        let [u, v] = &mut px.chroma;
        let mut lines: [Line; 12] = std::array::from_fn(|y| {
            let mut line = [0; 16];
            line[..8].copy_from_slice(&u[row(y)..][..8]);
            line[8..].copy_from_slice(&v[row(y)..][..8]);
            line
        });
        filter_chroma(&mut lines, outer, inner, edges.top, edges.inside);
        for (y, line) in lines.iter().enumerate() {
            u[row(y)..][..8].copy_from_slice(&line[..8]);
            v[row(y)..][..8].copy_from_slice(&line[8..]);
        }
    }
}

/// Filters the 4 parallel edges of a luma macroblock. `lines` starts 4 lines before it, and `last`
/// holds its last 4 lines.
#[inline(always)]
fn filter_lines(
    lines: &mut [Line; 16],
    last: &mut [Line; 4],
    simple: bool,
    outer: Edge,
    inner: Edge,
    first: bool,
    inside: bool,
) {
    let [
        a0,
        a1,
        a2,
        a3,
        b0,
        b1,
        b2,
        b3,
        c0,
        c1,
        c2,
        c3,
        d0,
        d1,
        d2,
        d3,
    ] = lines;
    let [e0, e1, e2, e3] = last;
    if simple {
        if first {
            simple_edge([a2, a3, b0, b1], outer);
        }
        if inside {
            simple_edge([b2, b3, c0, c1], inner);
            simple_edge([c2, c3, d0, d1], inner);
            simple_edge([d2, d3, e0, e1], inner);
        }
        return;
    }
    if first {
        outer_edge([a0, a1, a2, a3, b0, b1, b2, b3], outer);
    }
    if inside {
        inner_edge([b0, b1, b2, b3, c0, c1, c2, c3], inner);
        inner_edge([c0, c1, c2, c3, d0, d1, d2, d3], inner);
        inner_edge([d0, d1, d2, d3, e0, e1, e2, e3], inner);
    }
}

/// Filters the 2 parallel edges of the chroma blocks. `lines` starts 4 lines before them.
#[inline(always)]
fn filter_chroma(lines: &mut [Line; 12], outer: Edge, inner: Edge, first: bool, inside: bool) {
    let [a0, a1, a2, a3, b0, b1, b2, b3, c0, c1, c2, c3] = lines;
    if first {
        outer_edge([a0, a1, a2, a3, b0, b1, b2, b3], outer);
    }
    if inside {
        inner_edge([b0, b1, b2, b3, c0, c1, c2, c3], inner);
    }
}

/// The pixel as a signed value centred on 0 (`u2s` in the RFC), and back.
#[inline(always)]
fn signed(v: u8) -> i8 {
    (v ^ 0x80) as i8
}

#[inline(always)]
fn unsigned(v: i8) -> u8 {
    v as u8 ^ 0x80
}

/// All ones if the step across the edge is below the limit: `|p0 - q0| * 2 + |p1 - q1| / 2`.
#[inline(always)]
fn small_step(p1: u8, p0: u8, q0: u8, q1: u8, limit: u8) -> u8 {
    let step = p0.abs_diff(q0);
    let step = step.saturating_add(step);
    mask(step.saturating_add(p1.abs_diff(q1) >> 1) <= limit)
}

#[inline(always)]
fn mask(v: bool) -> u8 {
    if v { 0xff } else { 0 }
}

/// `clamp(outer + 3 * (q0 - p0))`, where `outer` is `clamp(p1 - q1)` or 0. All the additions go
/// the same way, so saturating each one gives the same value as clamping their sum.
#[inline(always)]
fn delta(outer: i8, p0: i8, q0: i8) -> i8 {
    let step = q0.saturating_sub(p0);
    outer
        .saturating_add(step)
        .saturating_add(step)
        .saturating_add(step)
}

/// The simple filter (§15.2). Pixels are ordered across the edge: p1, p0, q0, q1.
#[inline(always)]
fn simple_edge([p1, p0, q0, q1]: [&mut Line; 4], edge: Edge) {
    for i in 0..16 {
        let on = small_step(p1[i], p0[i], q0[i], q1[i], edge.limit) as i8;
        let (sp0, sq0) = (signed(p0[i]), signed(q0[i]));
        let a = delta(signed(p1[i]).saturating_sub(signed(q1[i])), sp0, sq0) & on;
        p0[i] = unsigned(sp0.saturating_add(a.saturating_add(3) >> 3));
        q0[i] = unsigned(sq0.saturating_sub(a.saturating_add(4) >> 3));
    }
}

/// Whether the normal filter applies at each position, and where the variance is high (§15.3).
#[inline(always)]
fn masks(px: [&Line; 8], edge: Edge) -> (Line, Line) {
    let [p3, p2, p1, p0, q0, q1, q2, q3] = px;
    let (mut on, mut high) = ([0; 16], [0; 16]);
    for i in 0..16 {
        let (dp, dq) = (p1[i].abs_diff(p0[i]), q1[i].abs_diff(q0[i]));
        let near = dp.max(dq);
        let far = (p3[i].abs_diff(p2[i]).max(p2[i].abs_diff(p1[i])))
            .max(q3[i].abs_diff(q2[i]).max(q2[i].abs_diff(q1[i])));
        on[i] = small_step(p1[i], p0[i], q0[i], q1[i], edge.limit)
            & mask(near.max(far) <= edge.interior);
        high[i] = mask(near > edge.high_variance);
    }
    (on, high)
}

/// The normal filter on an edge between macroblocks (§15.3).
#[inline(always)]
fn outer_edge([p3, p2, p1, p0, q0, q1, q2, q3]: [&mut Line; 8], edge: Edge) {
    let (on, high) = masks([p3, p2, p1, p0, q0, q1, q2, q3], edge);
    for i in 0..16 {
        let (on, high) = (on[i] as i8, high[i] as i8);
        let (sp2, sp1, sp0) = (signed(p2[i]), signed(p1[i]), signed(p0[i]));
        let (sq0, sq1, sq2) = (signed(q0[i]), signed(q1[i]), signed(q2[i]));
        let w = delta(sp1.saturating_sub(sq1), sp0, sq0) & on;
        // High variance: only the two pixels next to the edge change.
        let sharp = w & high;
        let (sp0, sq0) = (
            sp0.saturating_add(sharp.saturating_add(3) >> 3),
            sq0.saturating_sub(sharp.saturating_add(4) >> 3),
        );
        let w = i16::from(w & !high);
        let part = |weight: i16| ((weight * w + 63) >> 7) as i8;
        let (a0, a1, a2) = (part(27), part(18), part(9));
        p2[i] = unsigned(sp2.saturating_add(a2));
        p1[i] = unsigned(sp1.saturating_add(a1));
        p0[i] = unsigned(sp0.saturating_add(a0));
        q0[i] = unsigned(sq0.saturating_sub(a0));
        q1[i] = unsigned(sq1.saturating_sub(a1));
        q2[i] = unsigned(sq2.saturating_sub(a2));
    }
}

/// The normal filter on an edge inside a macroblock (§15.3).
#[inline(always)]
fn inner_edge([p3, p2, p1, p0, q0, q1, q2, q3]: [&mut Line; 8], edge: Edge) {
    let (on, high) = masks([p3, p2, p1, p0, q0, q1, q2, q3], edge);
    for i in 0..16 {
        let (on, high) = (on[i] as i8, high[i] as i8);
        let (sp1, sp0) = (signed(p1[i]), signed(p0[i]));
        let (sq0, sq1) = (signed(q0[i]), signed(q1[i]));
        let a = delta(sp1.saturating_sub(sq1) & high, sp0, sq0) & on;
        let (down, up) = (a.saturating_add(4) >> 3, a.saturating_add(3) >> 3);
        // At most 16: this does not overflow.
        let outer = (down.wrapping_add(1) >> 1) & !high;
        p1[i] = unsigned(sp1.saturating_add(outer));
        p0[i] = unsigned(sp0.saturating_add(up));
        q0[i] = unsigned(sq0.saturating_sub(down));
        q1[i] = unsigned(sq1.saturating_sub(outer));
    }
}

#[inline(always)]
fn line(px: &[u8], pos: usize) -> &Line {
    px[pos..].first_chunk().expect("the line is in the row")
}

#[inline(always)]
fn line_mut(px: &mut [u8], pos: usize) -> &mut Line {
    px[pos..].first_chunk_mut().expect("the line is in the row")
}

/// Interleaves the halves of 16 lines: applied 4 times, transposes them.
#[inline(always)]
fn interleave(v: &[Line; 16]) -> [Line; 16] {
    let mut out = [[0; 16]; 16];
    for i in 0..8 {
        let (a, b) = (&v[i], &v[i + 8]);
        for j in 0..8 {
            out[2 * i][2 * j] = a[j];
            out[2 * i][2 * j + 1] = b[j];
            out[2 * i + 1][2 * j] = a[8 + j];
            out[2 * i + 1][2 * j + 1] = b[8 + j];
        }
    }
    out
}

#[inline(always)]
fn transpose(v: &[Line; 16]) -> [Line; 16] {
    interleave(&interleave(&interleave(&interleave(v))))
}

/// The 16 columns from `pos`, over 16 rows, as lines.
#[inline(always)]
fn load_columns(px: &[u8], pos: usize, stride: usize) -> [Line; 16] {
    transpose(&std::array::from_fn(|y| *line(px, pos + y * stride)))
}

#[inline(always)]
fn store_columns(px: &mut [u8], pos: usize, stride: usize, lines: &[Line; 16]) {
    for (y, row) in transpose(lines).iter().enumerate() {
        *line_mut(px, pos + y * stride) = *row;
    }
}

/// The 4 columns from `pos`, over 16 rows, as lines.
#[inline(always)]
fn load_last_columns(px: &[u8], pos: usize, stride: usize) -> [Line; 4] {
    let mut lines = [[0; 16]; 4];
    for y in 0..16 {
        let row: &[u8; 4] = px[pos + y * stride..].first_chunk().expect("in the row");
        for (line, v) in lines.iter_mut().zip(row) {
            line[y] = *v;
        }
    }
    lines
}

#[inline(always)]
fn store_last_columns(px: &mut [u8], pos: usize, stride: usize, lines: &[Line; 4]) {
    for y in 0..16 {
        px[pos + y * stride..][..4].copy_from_slice(&lines.map(|line| line[y]));
    }
}

/// The 12 columns from `pos`, over the 8 rows of U then those of V, as lines.
#[inline(always)]
fn load_chroma_columns(u: &[u8], v: &[u8], pos: usize, stride: usize) -> [Line; 12] {
    let mut rows = [[0; 16]; 16];
    for y in 0..8 {
        rows[y][..12].copy_from_slice(&u[pos + y * stride..][..12]);
        rows[8 + y][..12].copy_from_slice(&v[pos + y * stride..][..12]);
    }
    let lines = transpose(&rows);
    std::array::from_fn(|x| lines[x])
}

#[inline(always)]
fn store_chroma_columns(u: &mut [u8], v: &mut [u8], pos: usize, stride: usize, lines: &[Line; 12]) {
    let mut columns = [[0; 16]; 16];
    columns[..12].copy_from_slice(lines);
    let rows = transpose(&columns);
    for y in 0..8 {
        u[pos + y * stride..][..12].copy_from_slice(&rows[y][..12]);
        v[pos + y * stride..][..12].copy_from_slice(&rows[8 + y][..12]);
    }
}
