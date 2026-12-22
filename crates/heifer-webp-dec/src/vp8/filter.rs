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

/// Pixels before a macroblock that its outer edges change or read, in both directions.
pub(super) const OVERLAP: usize = 4;

/// The pixels a macroblock filters: its own, after the overlap with the ones above and to the left.
/// Their fixed size spares bounds checks.
pub(super) struct Block {
    pub(super) luma: [[u8; 20]; 20],
    pub(super) chroma: [[[u8; 12]; 12]; 2],
}

/// Which outer edges of a macroblock are inside the picture, and whether its inner edges are
/// filtered.
#[derive(Clone, Copy)]
pub(super) struct Edges {
    pub(super) left: bool,
    pub(super) top: bool,
    pub(super) inside: bool,
}

/// Filters a macroblock: the vertical edges from left to right, then the horizontal ones.
pub(super) fn macroblock(px: &mut Block, simple: bool, strength: FilterStrength, edges: Edges) {
    if strength.limit == 0 {
        return;
    }
    let (outer, inner) = (Edge::outer(strength), Edge::inner(strength));
    if edges.left || edges.inside {
        let mut lines = load_luma_columns(&px.luma);
        filter_luma(&mut lines, simple, outer, inner, edges.left, edges.inside);
        store_luma_columns(&mut px.luma, &lines);
    }
    if edges.top || edges.inside {
        let mut lines = px.luma.map(|row| part(&row, OVERLAP));
        filter_luma(&mut lines, simple, outer, inner, edges.top, edges.inside);
        for (row, line) in px.luma.iter_mut().zip(&lines) {
            row[OVERLAP..].copy_from_slice(line);
        }
    }
    if simple {
        return;
    }
    if edges.left || edges.inside {
        let mut lines = load_chroma_columns(&px.chroma);
        filter_chroma(&mut lines, outer, inner, edges.left, edges.inside);
        store_chroma_columns(&mut px.chroma, &lines);
    }
    if edges.top || edges.inside {
        let [u, v] = &mut px.chroma;
        let mut lines: [Line; 12] = std::array::from_fn(|y| {
            let mut line = [0; 16];
            line[..8].copy_from_slice(&u[y][OVERLAP..]);
            line[8..].copy_from_slice(&v[y][OVERLAP..]);
            line
        });
        filter_chroma(&mut lines, outer, inner, edges.top, edges.inside);
        for ((u, v), line) in u.iter_mut().zip(v).zip(&lines) {
            u[OVERLAP..].copy_from_slice(&line[..8]);
            v[OVERLAP..].copy_from_slice(&line[8..]);
        }
    }
}

/// Filters the 4 parallel edges of a luma macroblock. `lines` starts 4 lines before it.
#[inline(always)]
fn filter_luma(
    lines: &mut [Line; 20],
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
        e0,
        e1,
        e2,
        e3,
    ] = lines;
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

/// `N` pixels of `row` from `start`.
#[inline(always)]
fn part<const N: usize>(row: &[u8], start: usize) -> [u8; N] {
    *row[start..].first_chunk().expect("a constant range")
}

/// Transposes two blocks of 8 rows of 8 pixels side by side: `rows[y]` has row `y` of both. In whole
/// words and without a loop: what the compiler makes of loops over bytes depends on link-time
/// optimization, and can be twice as slow.
#[inline(always)]
fn transpose(rows: [[u64; 2]; 8]) -> [[u64; 2]; 8] {
    /// Exchanges the high parts of `a` with the low parts of `b`.
    #[inline(always)]
    fn exchange(a: [u64; 2], b: [u64; 2], bits: u32, low: u64) -> ([u64; 2], [u64; 2]) {
        let first = |i: usize| a[i] & low | (b[i] & low) << bits;
        let second = |i: usize| a[i] >> bits & low | b[i] & !low;
        ([first(0), first(1)], [second(0), second(1)])
    }
    let [a, b, c, d, e, f, g, h] = rows;
    let wide = |a, b| exchange(a, b, 32, 0x0000_0000_FFFF_FFFF);
    let ((a, e), (b, f), (c, g), (d, h)) = (wide(a, e), wide(b, f), wide(c, g), wide(d, h));
    let pairs = |a, b| exchange(a, b, 16, 0x0000_FFFF_0000_FFFF);
    let ((a, c), (b, d), (e, g), (f, h)) = (pairs(a, c), pairs(b, d), pairs(e, g), pairs(f, h));
    let bytes = |a, b| exchange(a, b, 8, 0x00FF_00FF_00FF_00FF);
    let ((a, b), (c, d), (e, f), (g, h)) = (bytes(a, b), bytes(c, d), bytes(e, f), bytes(g, h));
    [a, b, c, d, e, f, g, h]
}

/// `std::array::from_fn` for 8 values, always unrolled.
#[inline(always)]
fn eight<T>(f: impl Fn(usize) -> T) -> [T; 8] {
    [f(0), f(1), f(2), f(3), f(4), f(5), f(6), f(7)]
}

/// A line from its two halves, and back.
#[inline(always)]
fn line([low, high]: [u64; 2]) -> Line {
    (u128::from(low) | u128::from(high) << 64).to_le_bytes()
}

#[inline(always)]
fn halves(line: &Line) -> [u64; 2] {
    [0, 8].map(|start| u64::from_le_bytes(part(line, start)))
}

/// 8 columns, from column `x`, of the last 8 rows of two blocks, as lines.
#[inline(always)]
fn load_columns(rows: impl Fn(usize) -> [u64; 2]) -> [Line; 8] {
    let c = transpose(eight(rows));
    eight(|x| line(c[x]))
}

#[inline(always)]
fn word(row: &[u8], x: usize) -> u64 {
    u64::from_le_bytes(part(row, x))
}

/// The 20 columns of the last 16 rows, as lines.
#[inline(always)]
fn load_luma_columns(px: &[[u8; 20]; 20]) -> [Line; 20] {
    let [a0, a1, a2, a3, b0, b1, b2, b3] =
        load_columns(|y| [word(&px[OVERLAP + y], 0), word(&px[OVERLAP + 8 + y], 0)]);
    let [c0, c1, c2, c3, d0, d1, d2, d3] =
        load_columns(|y| [word(&px[OVERLAP + y], 8), word(&px[OVERLAP + 8 + y], 8)]);
    let [.., e0, e1, e2, e3] =
        load_columns(|y| [word(&px[OVERLAP + y], 12), word(&px[OVERLAP + 8 + y], 12)]);
    [
        a0, a1, a2, a3, b0, b1, b2, b3, c0, c1, c2, c3, d0, d1, d2, d3, e0, e1, e2, e3,
    ]
}

#[inline(always)]
fn store_luma_columns(px: &mut [[u8; 20]; 20], lines: &[Line; 20]) {
    let first = transpose(eight(|x| halves(&lines[x])));
    let second = transpose(eight(|x| halves(&lines[8 + x])));
    let last = transpose(eight(|x| halves(&lines[12 + x])));
    for y in 0..8 {
        for bottom in 0..2 {
            let row = &mut px[OVERLAP + 8 * bottom + y];
            row[..8].copy_from_slice(&first[y][bottom].to_le_bytes());
            row[8..16].copy_from_slice(&second[y][bottom].to_le_bytes());
            row[16..].copy_from_slice(&last[y][bottom].to_le_bytes()[4..]);
        }
    }
}

/// The 12 columns of the last 8 rows of U, then of V, as lines.
#[inline(always)]
fn load_chroma_columns([u, v]: &[[[u8; 12]; 12]; 2]) -> [Line; 12] {
    let [a0, a1, a2, a3, b0, b1, b2, b3] =
        load_columns(|y| [word(&u[OVERLAP + y], 0), word(&v[OVERLAP + y], 0)]);
    let [.., c0, c1, c2, c3] =
        load_columns(|y| [word(&u[OVERLAP + y], 4), word(&v[OVERLAP + y], 4)]);
    [a0, a1, a2, a3, b0, b1, b2, b3, c0, c1, c2, c3]
}

#[inline(always)]
fn store_chroma_columns(px: &mut [[[u8; 12]; 12]; 2], lines: &[Line; 12]) {
    let first = transpose(eight(|x| halves(&lines[x])));
    let last = transpose(eight(|x| halves(&lines[4 + x])));
    for (plane, px) in px.iter_mut().enumerate() {
        for y in 0..8 {
            px[OVERLAP + y][..8].copy_from_slice(&first[y][plane].to_le_bytes());
            px[OVERLAP + y][8..].copy_from_slice(&last[y][plane].to_le_bytes()[4..]);
        }
    }
}
