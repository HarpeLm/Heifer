//! Sample kernels of inter prediction (§7.11.3.4, §7.11.3.5, §7.11.3.14): sub-pixel filters of
//! unscaled references, warps, and the blending of two predictions.
//!
//! A block predicted from one reference is written straight as samples (`Pixels`). A block of a
//! compound is kept as 16-bit intermediates (`Raw`), less [`Lanes::BIAS`] so that every value
//! fits. The filter taps are all even, so half of each is enough and 8-bit samples are filtered in
//! 16 bits.

use std::ops::Range;
use std::sync::OnceLock;

use crate::decode::SamplePlanes;
use crate::predict::Sample;
use crate::spec_tables::{SUBPEL_FILTERS, WARPED_FILTERS};

/// How the samples of a depth are filtered.
pub trait Lanes: Copy {
    /// What holds the sum of a filter with half taps: 16 bits are enough for 255 * 92.
    type Acc: Acc;
    /// What `Raw` predictions made of these samples are less by: with 10 and 12 bits they go from
    /// -20588 to 36956.
    const BIAS: i32;
    /// A sample less `CENTER`: 8 signed bits, which are multiplied faster than 16.
    type Centered: Copy + Default + Widen + Send + Sync;
    const CENTER: i32;
    fn centered(self) -> Self::Centered;
    /// `samples` if they are centered as they are.
    fn all_centered(samples: &[Self]) -> Option<&[Self::Centered]>;
}

impl Lanes for u8 {
    type Acc = i16;
    const BIAS: i32 = 0;
    type Centered = i8;
    const CENTER: i32 = 128;
    #[inline(always)]
    fn centered(self) -> i8 {
        (self ^ 128) as i8
    }
    fn all_centered(_: &[u8]) -> Option<&[i8]> {
        None
    }
}

impl Lanes for u16 {
    type Acc = i32;
    const BIAS: i32 = 1 << 13;
    type Centered = u16;
    const CENTER: i32 = 0;
    #[inline(always)]
    fn centered(self) -> u16 {
        self
    }
    fn all_centered(samples: &[u16]) -> Option<&[u16]> {
        Some(samples)
    }
}

/// A sample less `Lanes::CENTER`.
pub trait Widen {
    fn widen(self) -> i16;
}

impl Widen for i8 {
    #[inline(always)]
    fn widen(self) -> i16 {
        self.into()
    }
}

impl Widen for i16 {
    #[inline(always)]
    fn widen(self) -> i16 {
        self
    }
}

impl Widen for u16 {
    #[inline(always)]
    fn widen(self) -> i16 {
        self as i16
    }
}

pub trait Acc: Copy + Default {
    fn new(v: i32) -> Self;
    fn mla(self, v: i16, tap: i16) -> Self;
    /// `(self + round) >> shift`, which fits in 16 bits.
    fn shift(self, round: i32, shift: u32) -> i16;
}

impl Acc for i16 {
    #[inline(always)]
    fn new(v: i32) -> i16 {
        v as i16
    }
    #[inline(always)]
    fn mla(self, v: i16, tap: i16) -> i16 {
        self.wrapping_add(v.wrapping_mul(tap))
    }
    #[inline(always)]
    fn shift(self, round: i32, shift: u32) -> i16 {
        self.wrapping_add(round as i16) >> shift
    }
}

impl Acc for i32 {
    #[inline(always)]
    fn new(v: i32) -> i32 {
        v
    }
    #[inline(always)]
    fn mla(self, v: i16, tap: i16) -> i32 {
        self + i32::from(v) * i32::from(tap)
    }
    #[inline(always)]
    fn shift(self, round: i32, shift: u32) -> i16 {
        ((self + round) >> shift) as i16
    }
}

/// `Warped_Filters` from its middle: what a position selects is its bits 10 to 17, which need no
/// check.
static WARP_TAPS: [[i8; 8]; 256] = {
    let mut taps = [[0; 8]; 256];
    let mut i = 0;
    while i < WARPED_FILTERS.len() {
        taps[(i + 192) % 256] = WARPED_FILTERS[i];
        i += 1;
    }
    taps
};

/// The sum of the filter at `s` over `v`.
#[inline(always)]
fn warp_sum<A: Acc, V: Copy + Widen>(v: &[V], s: i32) -> A {
    let v: &[V; 8] = v.try_into().expect("8 values");
    let taps = &WARP_TAPS[(s >> 10 & 255) as usize];
    let mut sum = A::default();
    for t in 0..8 {
        sum = sum.mla(v[t].widen(), i16::from(taps[t]));
    }
    sum
}

/// The horizontal filters of a warp over 15 rows (the last of `rows` is not used), column by
/// column as the vertical filters read them. `s` is the position of the first filter, in the first
/// row; `alpha` and `beta` its steps by column and by row.
///
/// Compilers vectorize it, and [`warp_vertical`], only out of line, when the filters that follow
/// each other read values that do not overlap and when their sums go to memory before they are
/// rounded.
#[inline(never)]
fn warp_horizontal<S: Lanes>(
    rows: &[[S::Centered; 16]; 16],
    s: i32,
    alpha: i32,
    beta: i32,
    shift: u32,
    columns: &mut [[i16; 16]; 8],
) {
    // The taps add up to 128.
    let center = (S::CENTER << 7 >> shift) as i16;
    let round = 1 << (shift - 1);
    let mut s = s + 512;
    for (k, column) in columns.iter_mut().enumerate() {
        let mut sums = [S::Acc::default(); 16];
        let mut at = s;
        for (sum, row) in sums.iter_mut().zip(&rows[..15]) {
            *sum = warp_sum(&row[k..k + 8], at);
            at += beta;
        }
        s += alpha;
        for (out, sum) in column.iter_mut().zip(&sums) {
            *out = sum.shift(round, shift) + center;
        }
    }
}

/// The vertical filters of a warp, to 8 rows.
#[inline(never)]
fn warp_vertical(
    columns: &[[i16; 16]; 8],
    s: i32,
    gamma: i32,
    delta: i32,
    (round, shift): (i32, u32),
    out: &mut [[i16; 8]; 8],
) {
    let mut s = s + 512;
    for (r, out) in out.iter_mut().enumerate() {
        let mut sums = [0i32; 8];
        let mut at = s;
        for (sum, column) in sums.iter_mut().zip(columns) {
            *sum = warp_sum(&column[r..r + 8], at);
            at += gamma;
        }
        s += delta;
        for (out, sum) in out.iter_mut().zip(&sums) {
            *out = sum.shift(round, shift);
        }
    }
}

/// The filters of 8 columns, from their first taps to their last. Out of line, or what compilers know
/// of the taps spoils the sums.
#[inline(never)]
fn warp_columns(s: i32, alpha: i32) -> [[i8; 8]; 8] {
    let mut taps = [[0; 8]; 8];
    let mut s = s + 512;
    for k in 0..8 {
        for (taps, &tap) in taps.iter_mut().zip(&WARP_TAPS[(s >> 10 & 255) as usize]) {
            taps[k] = tap;
        }
        s += alpha;
    }
    taps
}

/// [`warp_horizontal`] where `beta` is 0: every row has the same filters. To rows, 8 columns at a
/// time.
///
/// Compilers do better with `round` where the sums start, and with one that is not a constant.
#[inline(never)]
fn warp_horizontal_same<S: Lanes>(
    rows: &[[S::Centered; 16]; 16],
    s: i32,
    alpha: i32,
    (round, shift): (i32, u32),
    out: &mut [[i16; 8]; 15],
) {
    let shift = if size_of::<S>() == 1 { 3 } else { shift };
    let center = (S::CENTER << 7 >> shift) as i16;
    let taps = warp_columns(s, alpha);
    for (out, row) in out.iter_mut().zip(rows) {
        let mut sums = [S::Acc::new(round); 8];
        for t in 0..8 {
            for k in 0..8 {
                sums[k] = sums[k].mla(row[t + k].widen(), taps[t][k].into());
            }
        }
        for k in 0..8 {
            out[k] = sums[k].shift(0, shift) + center;
        }
    }
}

/// [`warp_vertical`] where `gamma` is 0: every column has the same filters. From rows.
#[inline(never)]
fn warp_vertical_same(
    rows: &[[i16; 8]; 15],
    s: i32,
    delta: i32,
    (round, shift): (i32, u32),
    out: &mut [[i16; 8]; 8],
) {
    let mut s = s + 512;
    for (out, rows) in out.iter_mut().zip(rows.windows(8)) {
        let rows: &[[i16; 8]; 8] = rows.try_into().expect("8 rows");
        let taps = &WARP_TAPS[(s >> 10 & 255) as usize];
        s += delta;
        let mut sums = [round; 8];
        for t in 0..8 {
            for k in 0..8 {
                sums[k] = sums[k].mla(rows[t][k], taps[t].into());
            }
        }
        for k in 0..8 {
            out[k] = sums[k].shift(0, shift);
        }
    }
}

/// The samples of a frame, in bands of rows from the top: each is there once it is decoded.
pub(crate) type Bands = [OnceLock<SamplePlanes>];

/// A plane of a reference frame and its last valid coordinates.
#[derive(Clone, Copy)]
pub(crate) struct RefPlane<'a> {
    pub bands: &'a Bands,
    /// Every band but the last has 2 to this power rows of the plane. All but the first start with
    /// another row.
    pub band_log2: u32,
    pub plane: usize,
    pub stride: usize,
    pub last_x: i32,
    pub last_y: i32,
}

impl RefPlane<'_> {
    /// The rows of a band: none if it is not there, or has samples of another type.
    #[inline(always)]
    fn band<S: Sample>(&self, band: usize) -> &[S] {
        let planes = self.bands.get(band).and_then(OnceLock::get);
        let samples = planes.and_then(S::planes).map(|planes| &planes[self.plane]);
        let start = if band > 0 { self.stride } else { 0 };
        samples.and_then(|s| s.get(start..)).unwrap_or_default()
    }

    /// The rows of a block, `h` from `y`, in runs that each are in one band: `window()` then has
    /// nothing to copy.
    #[inline]
    fn by_band(&self, y: i32, h: usize) -> impl Iterator<Item = Range<usize>> {
        let rows = 1 << self.band_log2;
        let mut next = 0;
        std::iter::from_fn(move || {
            let start = next;
            // Those above the plane are a run too.
            let before = (y + start as i32) as u32 as usize & (rows - 1);
            next = h.min(start + rows - before);
            (start < h).then_some(start..next)
        })
    }

    /// The `w`×`h` samples at `x`, `y` and their stride: in place, or in `buf` when they are in two
    /// bands or when some are outside of the plane, whose edges are repeated.
    #[inline]
    fn window<'b, S: Sample>(
        &'b self,
        x: i32,
        y: i32,
        w: usize,
        h: usize,
        buf: &'b mut Vec<S>,
    ) -> (&'b [S], usize) {
        let (right, bottom) = (x + w as i32 - 1, y + h as i32 - 1);
        if x >= 0 && y >= 0 && right <= self.last_x && bottom <= self.last_y {
            let band = y >> self.band_log2;
            if bottom >> self.band_log2 == band {
                let start = (y - (band << self.band_log2)) as usize * self.stride + x as usize;
                let end = start + (h - 1) * self.stride + w;
                if let Some(samples) = self.band(band as usize).get(start..end) {
                    return (samples, self.stride);
                }
            }
        }
        self.pad(x, y, w, h, buf);
        (buf, w)
    }

    #[cold]
    #[inline(never)]
    fn pad<S: Sample>(&self, x: i32, y: i32, w: usize, h: usize, buf: &mut Vec<S>) {
        // Written 16 samples at a time, over the start of the next row: calls to `memcpy` cost more.
        const STEP: usize = 16;
        let buf = at_least(buf, w * h + STEP);
        let left = (-x).clamp(0, w as i32) as usize;
        let inside = (self.last_x + 1 - x).clamp(0, w as i32) as usize;
        let (mut band, mut samples) = (usize::MAX, &[][..]);
        for r in 0..h {
            let row = (y + r as i32).clamp(0, self.last_y);
            let of = (row >> self.band_log2) as usize;
            if of != band {
                (band, samples) = (of, self.band(of));
            }
            let start = (row - ((of as i32) << self.band_log2)) as usize * self.stride;
            let row = samples.get(start..).unwrap_or_default();
            // Never 0: what a block needs is there before it is predicted.
            let edge = |x: i32| [row.get(x as usize).copied().unwrap_or(S::ZERO); STEP];
            let out = &mut buf[r * w..];
            for at in (0..left).step_by(STEP) {
                *out[at..].first_chunk_mut().expect("a step more") = edge(0);
            }
            for at in (left..inside).step_by(STEP) {
                let from = row.get((x + at as i32) as usize..).unwrap_or_default();
                let to = out[at..].first_chunk_mut::<STEP>().expect("a step more");
                if let Some(from) = from.first_chunk() {
                    *to = *from;
                } else {
                    to[..from.len()].copy_from_slice(from);
                }
            }
            for at in (inside..w).step_by(STEP) {
                *out[at..].first_chunk_mut().expect("a step more") = edge(self.last_x);
            }
        }
    }
}

/// Memory reused from block to block.
#[derive(Default)]
pub(crate) struct Scratch<S: Sample> {
    window: Vec<S>,
    /// The samples of a horizontal filter less `Lanes::CENTER`.
    centered: Vec<S::Centered>,
    /// What the first pass of a filter leaves to the second.
    first: Vec<i16>,
    /// A block before it is stored as samples.
    block: Vec<i16>,
}

/// The rounding of a sequence's bit depth: `InterRound0`, and the bits that are left after both
/// rounds of a compound (`InterPostRound`).
#[derive(Clone, Copy)]
pub(crate) struct Depth {
    pub round0: u32,
    pub post: u32,
    /// The largest sample.
    pub max: i16,
}

impl Depth {
    pub fn new(bit_depth: u32) -> Self {
        let (round0, post) = if bit_depth == 12 { (5, 2) } else { (3, 4) };
        Self {
            round0,
            post,
            max: ((1 << bit_depth) - 1) as i16,
        }
    }

    /// The same, but constants for 8-bit samples: narrowing then is one instruction.
    #[inline(always)]
    fn known<S>(self) -> Self {
        if size_of::<S>() == 1 {
            Self::new(8)
        } else {
            self
        }
    }
}

/// How predicted samples are kept.
pub(crate) trait Kind<S: Sample> {
    type Out: Copy;
    /// `InterRound1`.
    fn round1(d: Depth) -> u32;
    /// From a value after both rounds.
    fn rounded(v: i32, max: i16) -> Self::Out;
    /// Stores values after both rounds less [`Self::BIAS`].
    fn put(rows: &[[i16; 8]; 8], max: i16, out: &mut [Self::Out], out_stride: usize);
    /// `block( rows )` fills the rows of a `W` samples wide block, `h` of them, with values after
    /// both rounds less [`Self::BIAS`].
    fn store<const W: usize>(
        size: (usize, usize),
        max: i16,
        out: &mut [Self::Out],
        out_stride: usize,
        buf: &mut Vec<i16>,
        block: impl FnOnce(&mut [[i16; W]]),
    );
    /// A block that is not filtered.
    fn copy<const W: usize>(
        src: &[S],
        stride: usize,
        size: (usize, usize),
        d: Depth,
        out: &mut [Self::Out],
        out_stride: usize,
    );
    const BIAS: i32;
}

pub(crate) enum Pixels {}
pub(crate) enum Raw {}

impl<S: Sample> Kind<S> for Pixels {
    type Out = S;
    const BIAS: i32 = 0;
    fn round1(d: Depth) -> u32 {
        14 - d.round0
    }
    #[inline(always)]
    fn rounded(v: i32, max: i16) -> S {
        S::from_i32_clamped(v, i32::from(max))
    }
    #[inline(always)]
    fn put(rows: &[[i16; 8]; 8], max: i16, out: &mut [S], out_stride: usize) {
        store_pixels(rows, 8, max, out, out_stride);
    }
    #[inline(always)]
    fn store<const W: usize>(
        (w, h): (usize, usize),
        max: i16,
        out: &mut [S],
        out_stride: usize,
        buf: &mut Vec<i16>,
        block: impl FnOnce(&mut [[i16; W]]),
    ) {
        let rows = at_least(buf, W * h).as_chunks_mut::<W>().0;
        block(rows);
        store_pixels(rows, w, max, out, out_stride);
    }
    /// Out of line, as `average_w()`.
    #[inline(never)]
    fn copy<const W: usize>(
        src: &[S],
        stride: usize,
        (w, h): (usize, usize),
        _: Depth,
        out: &mut [S],
        out_stride: usize,
    ) {
        for (out, row) in out.chunks_mut(out_stride).zip(src.chunks(stride)).take(h) {
            if w < W {
                out[..w].copy_from_slice(&row[..w]);
            } else {
                out[..W].copy_from_slice(&row[..W]);
            }
        }
    }
}

impl<S: Sample> Kind<S> for Raw {
    type Out = i16;
    const BIAS: i32 = S::BIAS;
    fn round1(_: Depth) -> u32 {
        7
    }
    #[inline(always)]
    fn rounded(v: i32, _: i16) -> i16 {
        (v - S::BIAS) as i16
    }
    #[inline(always)]
    fn put(rows: &[[i16; 8]; 8], _: i16, out: &mut [i16], out_stride: usize) {
        for (out, row) in out.chunks_mut(out_stride).zip(rows) {
            out[..8].copy_from_slice(row);
        }
    }
    #[inline(always)]
    fn store<const W: usize>(
        (_, h): (usize, usize),
        _: i16,
        out: &mut [i16],
        _: usize,
        _: &mut Vec<i16>,
        block: impl FnOnce(&mut [[i16; W]]),
    ) {
        // The blocks of a compound are packed, and at least 4 samples wide.
        block(&mut out.as_chunks_mut::<W>().0[..h]);
    }
    fn copy<const W: usize>(
        src: &[S],
        stride: usize,
        (_, h): (usize, usize),
        d: Depth,
        out: &mut [i16],
        _: usize,
    ) {
        widen::<S, W>(
            src,
            stride,
            d.post,
            S::BIAS,
            &mut out.as_chunks_mut().0[..h],
        );
    }
}

/// The first `len` values of `buf`, which only grows.
pub(crate) fn at_least<T: Copy + Default>(buf: &mut Vec<T>, len: usize) -> &mut [T] {
    if buf.len() < len {
        buf.resize(len, T::default());
    }
    &mut buf[..len]
}

#[inline(never)]
fn store_pixels<S: Sample, const W: usize>(
    rows: &[[i16; W]],
    w: usize,
    max: i16,
    out: &mut [S],
    out_stride: usize,
) {
    let max = if size_of::<S>() == 1 { 255 } else { max };
    for (out, row) in out.chunks_mut(out_stride).zip(rows) {
        if w < W {
            for (out, v) in out[..w].iter_mut().zip(row) {
                *out = S::from_i16((*v).max(0).min(max));
            }
            continue;
        }
        let out: &mut [S; W] = out.first_chunk_mut().expect("W samples");
        for (out, v) in out.iter_mut().zip(row) {
            *out = S::from_i16((*v).max(0).min(max));
        }
    }
}

/// The samples at `src`, times `1 << shift`, less `bias`.
#[inline(never)]
fn widen<S: Sample, const W: usize>(
    src: &[S],
    stride: usize,
    shift: u32,
    bias: i32,
    out: &mut [[i16; W]],
) {
    for (out, row) in out.iter_mut().zip(src.chunks(stride)) {
        let row: &[S; W] = row.first_chunk().expect("W samples");
        for (out, v) in out.iter_mut().zip(row) {
            *out = (v.to_i16() << shift).wrapping_sub(bias as i16);
        }
    }
}

/// The samples at `src`, less `Lanes::CENTER`: `W` per row, then the last `N` of the `w` that the
/// filters read, over some of those again. Rows of a known length need no loop.
#[inline(never)]
fn center<S: Sample, const W: usize, const N: usize>(
    src: &[S],
    stride: usize,
    w: usize,
    out: &mut [S::Centered],
    out_stride: usize,
) {
    for (out, row) in out.chunks_exact_mut(out_stride).zip(src.chunks(stride)) {
        let (out, row) = (&mut out[..w], &row[..w]);
        let to: &mut [S::Centered; W] = out.first_chunk_mut().expect("W samples");
        for (out, v) in to.iter_mut().zip(row) {
            *out = v.centered();
        }
        let to: &mut [S::Centered; N] = out.last_chunk_mut().expect("N samples");
        for (out, v) in to.iter_mut().zip(&row[w - N..]) {
            *out = v.centered();
        }
    }
}

/// A filter along rows, `N` samples at a time: the sums of the half taps `taps` and of `round`,
/// shifted by `shift`.
#[inline(never)]
fn horizontal<S: Sample, const W: usize, const N: usize, const T: usize>(
    src: &[S::Centered],
    stride: usize,
    taps: &[i8; T],
    round: i32,
    shift: u32,
    out: &mut [[i16; W]],
) {
    // The half taps add up to 64.
    let start = [S::Acc::new(round + (S::CENTER << 6)); N];
    match shift {
        // The shift of 8-bit samples before a vertical filter.
        2 if size_of::<S>() == 1 => {
            horizontal_by::<S, W, N>(src, stride, taps, |_| start, 2, out);
        }
        _ => horizontal_by::<S, W, N>(src, stride, taps, |_| start, shift, out),
    }
}

/// [`horizontal()`] with 8 taps. Their number is not a constant, or compilers make each sum on its
/// own instead of `N` together.
#[inline(never)]
fn horizontal_long<S: Sample, const W: usize, const N: usize>(
    src: &[S::Centered],
    stride: usize,
    taps: &[i8],
    round: i32,
    shift: u32,
    out: &mut [[i16; W]],
) {
    // Without this bound, the loop over the taps is unrolled for long filters.
    let taps = &taps[..taps.len().min(8)];
    let start = [S::Acc::new(round + (S::CENTER << 6)); N];
    horizontal_by::<S, W, N>(src, stride, taps, |_| start, shift, out);
}

/// The last 2 taps of 8, for sums that fit in 16 bits: `out` has those of the others.
#[inline(never)]
fn horizontal_end<S: Sample, const W: usize, const N: usize>(
    src: &[S::Centered],
    stride: usize,
    taps: &[i8; 2],
    shift: u32,
    out: &mut [[i16; W]],
) {
    let start = |sums: &[i16; N]| sums.map(|v| S::Acc::new(v.into()));
    match shift {
        2 if size_of::<S>() == 1 => horizontal_by::<S, W, N>(src, stride, taps, start, 2, out),
        _ => horizontal_by::<S, W, N>(src, stride, taps, start, shift, out),
    }
}

/// The sums of `taps` and of what `start` makes of `out`, shifted by `shift`.
#[inline(always)]
fn horizontal_by<S: Sample, const W: usize, const N: usize>(
    src: &[S::Centered],
    stride: usize,
    taps: &[i8],
    start: impl Fn(&[i16; N]) -> [S::Acc; N],
    shift: u32,
    out: &mut [[i16; W]],
) {
    for (out, row) in out.iter_mut().zip(src.chunks(stride)) {
        let row = &row[..W + taps.len() - 1];
        for (k, out) in out.as_chunks_mut::<N>().0.iter_mut().enumerate() {
            // Compilers do better with the rounding here than after the sums.
            let mut acc = start(out);
            for (v, &tap) in row[k * N..].windows(N).zip(taps) {
                for i in 0..N {
                    acc[i] = acc[i].mla(v[i].widen(), tap.into());
                }
            }
            for i in 0..N {
                out[i] = acc[i].shift(0, shift);
            }
        }
    }
}

/// A filter along columns, `N` at a time: the sums of the half taps `taps` and of `round`, shifted by
/// `shift`.
#[inline(never)]
fn vertical<S: Sample, A: Acc, const W: usize, const N: usize, const T: usize>(
    rows: &[[i16; W]],
    taps: &[i8; T],
    round: i32,
    shift: u32,
    out: &mut [[i16; W]],
) {
    // The shifts of 8-bit samples, after a horizontal filter and without.
    match (shift, size_of::<A>()) {
        (10, 4) if size_of::<S>() == 1 => vertical_by::<A, W, N, T>(rows, taps, round, 10, out),
        (6, _) if size_of::<S>() == 1 => vertical_by::<A, W, N, T>(rows, taps, round, 6, out),
        (2, 2) if size_of::<S>() == 1 => vertical_by::<A, W, N, T>(rows, taps, round, 2, out),
        _ => vertical_by::<A, W, N, T>(rows, taps, round, shift, out),
    }
}

#[inline(always)]
fn vertical_by<A: Acc, const W: usize, const N: usize, const T: usize>(
    rows: &[[i16; W]],
    taps: &[i8; T],
    round: i32,
    shift: u32,
    out: &mut [[i16; W]],
) {
    for (out, rows) in out.iter_mut().zip(rows.windows(T)) {
        let rows: &[[i16; W]; T] = rows.try_into().expect("T rows");
        for (k, out) in out.as_chunks_mut::<N>().0.iter_mut().enumerate() {
            // As in `horizontal_by()`.
            let mut acc = [A::new(round); N];
            for t in 0..T {
                let v: &[i16; N] = &rows[t].as_chunks().0[k];
                for i in 0..N {
                    acc[i] = acc[i].mla(v[i], taps[t].into());
                }
            }
            for i in 0..N {
                out[i] = acc[i].shift(0, shift);
            }
        }
    }
}

/// `Subpel_Filters`, whose taps are all even, halved.
static HALF_FILTERS: [[[i8; 8]; 16]; 6] = {
    let mut taps = [[[0; 8]; 16]; 6];
    let mut i = 0;
    while i < 6 * 16 * 8 {
        let (filter, at, t) = (i / 128, i / 8 % 16, i % 8);
        taps[filter][at][t] = (SUBPEL_FILTERS[filter][at][t] >> 1) as i8;
        i += 1;
    }
    taps
};

/// The `T` taps in the middle.
#[inline(always)]
fn middle<const T: usize>(taps: &[i8; 8]) -> &[i8; T] {
    taps[(8 - T) / 2..].first_chunk().expect("T taps")
}

/// The block inter prediction process (§7.11.3.4) from a reference of the frame's size: `w`×`h`
/// samples at `x`, `y` in 1/1024 samples, with the `InterpFilters` `filters` (vertical first).
/// `Raw` blocks are packed: their stride is `w`.
#[allow(clippy::too_many_arguments)] // The block, its source, its destination.
pub(crate) fn translate<S: Sample, K: Kind<S>>(
    src: &RefPlane<'_>,
    at: (i32, i32),
    size: (usize, usize),
    filters: [u8; 2],
    d: Depth,
    out: &mut [K::Out],
    stride: usize,
    scratch: &mut Scratch<S>,
) {
    match size.0 {
        2 | 4 => translate_w::<S, K, 4, 4, 4>(src, at, size, filters, d, out, stride, scratch),
        8 => translate_w::<S, K, 8, 8, 8>(src, at, size, filters, d, out, stride, scratch),
        16 => translate_w::<S, K, 16, 16, 8>(src, at, size, filters, d, out, stride, scratch),
        32 => translate_w::<S, K, 32, 16, 8>(src, at, size, filters, d, out, stride, scratch),
        64 => translate_w::<S, K, 64, 16, 8>(src, at, size, filters, d, out, stride, scratch),
        _ => translate_w::<S, K, 128, 16, 8>(src, at, size, filters, d, out, stride, scratch),
    }
}

/// [`translate()`] of a block `W` samples wide (2 in 4), filtered `N` at a time in 16 bits, and `E`
/// in 32.
#[allow(clippy::too_many_arguments)] // As `translate()`.
fn translate_w<S: Sample, K: Kind<S>, const W: usize, const N: usize, const E: usize>(
    src: &RefPlane<'_>,
    (x, y): (i32, i32),
    (w, h): (usize, usize),
    filters: [u8; 2],
    d: Depth,
    out: &mut [K::Out],
    out_stride: usize,
    scratch: &mut Scratch<S>,
) {
    // 4-tap variants for small blocks: EIGHTTAP and EIGHTTAP_SHARP use set 4, EIGHTTAP_SMOOTH 5.
    let narrow = |filter: u8, size: usize| match (filter, size <= 4) {
        (0 | 2, true) => 4,
        (1, true) => 5,
        _ => usize::from(filter),
    };
    let (fx, fy) = ((x >> 6 & 15) as usize, (y >> 6 & 15) as usize);
    let (x, y) = (x >> 10, y >> 10);
    let taps_h = &HALF_FILTERS[narrow(filters[1], w)][fx];
    let taps_v = &HALF_FILTERS[narrow(filters[0], h)][fy];
    // The taps from the first to the last that is not 0, and how many samples come before.
    let long = |taps: &[i8; 8]| match () {
        () if taps[0] != 0 || taps[7] != 0 => (8, 3),
        () if taps[1] != 0 || taps[6] != 0 => (6, 2),
        () => (4, 1),
    };
    let ((long_h, left), (long_v, above)) = (long(taps_h), long(taps_v));
    let Scratch {
        window,
        centered,
        first,
        block,
    } = scratch;
    let round0 = 1 << (d.round0 - 2);
    let shift1 = K::round1(d) - 1;
    // Half taps alone, in one direction, round as both would.
    let one_shift = d.round0 + shift1 - 7;
    let filter_v = |rows: &[[i16; W]], shift: u32, wide: bool, out: &mut [[i16; W]]| {
        let round = (1 << (shift - 1)) - (K::BIAS << shift);
        match (long_v, wide) {
            (8, true) => vertical::<S, i32, W, E, 8>(rows, middle(taps_v), round, shift, out),
            (6, true) => vertical::<S, i32, W, E, 6>(rows, middle(taps_v), round, shift, out),
            (_, true) => vertical::<S, i32, W, E, 4>(rows, middle(taps_v), round, shift, out),
            (8, false) => vertical::<S, S::Acc, W, N, 8>(rows, middle(taps_v), round, shift, out),
            (6, false) => vertical::<S, S::Acc, W, N, 6>(rows, middle(taps_v), round, shift, out),
            (_, false) => vertical::<S, S::Acc, W, N, 4>(rows, middle(taps_v), round, shift, out),
        }
    };
    let mut filter_h = |src: &[S], stride: usize, round: i32, shift: u32, out: &mut [[i16; W]]| {
        let (src, to) = if let Some(src) = S::all_centered(src) {
            (src, stride)
        } else {
            let to = W + 16;
            let buf = at_least(centered, to * out.len());
            center::<S, W, N>(src, stride, W + long_h - 1, buf, to);
            (&*buf, to)
        };
        match long_h {
            8 if size_of::<S>() == 1 => {
                let first = taps_h.first_chunk().expect("6 taps");
                let end = taps_h.last_chunk().expect("2 taps");
                horizontal::<S, W, N, 6>(src, to, first, round, 0, out);
                horizontal_end::<S, W, N>(&src[6..], to, end, shift, out);
            }
            8 => horizontal_long::<S, W, N>(src, to, taps_h, round, shift, out),
            6 => horizontal::<S, W, N, 6>(src, to, middle(taps_h), round, shift, out),
            _ => horizontal::<S, W, N, 4>(src, to, middle(taps_h), round, shift, out),
        }
    };
    let (x_left, y_above) = (x - left, y - above);
    let (cols, rows) = (W + long_h - 1, h + long_v - 1);
    let (size, max) = ((w, h), d.max);
    match (fx != 0, fy != 0) {
        (false, false) => {
            for rows in src.by_band(y, h) {
                let (y, h) = (y + rows.start as i32, rows.len());
                let (src, stride) = src.window(x, y, W, h, window);
                let out = &mut out[rows.start * out_stride..];
                K::copy::<W>(src, stride, (w, h), d, out, out_stride);
            }
        }
        (true, false) => {
            // Rounded by `InterRound0`, then by the bits left.
            let mut round = 1 << (one_shift - 1);
            if one_shift + 1 > d.round0 {
                round += round0;
            }
            K::store::<W>(size, max, out, out_stride, block, |out| {
                let round = round - (K::BIAS << one_shift);
                for rows in src.by_band(y, h) {
                    let y = y + rows.start as i32;
                    let (src, stride) = src.window(x_left, y, cols, rows.len(), window);
                    filter_h(src, stride, round, one_shift, &mut out[rows]);
                }
            });
        }
        (false, true) => {
            let filtered = at_least(first, W * rows).as_chunks_mut::<W>().0;
            for rows in src.by_band(y_above, rows) {
                let y = y_above + rows.start as i32;
                let (src, stride) = src.window(x, y, W, rows.len(), window);
                widen(src, stride, 0, 0, &mut filtered[rows]);
            }
            K::store::<W>(size, max, out, out_stride, block, |out| {
                filter_v(filtered, one_shift, false, out);
            });
        }
        (true, true) => {
            let filtered = at_least(first, W * rows).as_chunks_mut::<W>().0;
            for rows in src.by_band(y_above, rows) {
                let y = y_above + rows.start as i32;
                let (src, stride) = src.window(x_left, y, cols, rows.len(), window);
                filter_h(src, stride, round0, d.round0 - 1, &mut filtered[rows]);
            }
            K::store::<W>(size, max, out, out_stride, block, |out| {
                filter_v(filtered, shift1, true, out);
            });
        }
    }
}

/// The block warp process (§7.11.3.5) over a whole `w`×`h` block, 8×8 samples at a time.
/// `shear` are the parameters of the setup shear process for the warp `p`.
#[allow(clippy::too_many_arguments)] // The block, its source, its destination, the warp.
pub(crate) fn warp<S: Sample, K: Kind<S>>(
    src: &RefPlane<'_>,
    (sx, sy): (usize, usize),
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    p: &[i32; 6],
    [alpha, beta, gamma, delta]: [i32; 4],
    d: Depth,
    out: &mut [K::Out],
    out_stride: usize,
    scratch: &mut Scratch<S>,
) {
    // 15 rows and columns, and a last one that nothing uses.
    let mut centered = [[S::Centered::default(); 16]; 16];
    let mut columns = [[0i16; 16]; 8];
    let mut first = [[0i16; 8]; 15];
    let mut rows = [[0; 8]; 8];
    let shift = K::round1(d);
    let round = (1 << (shift - 1)) - (K::BIAS << shift);
    for y8 in (0..h).step_by(8) {
        for x8 in (0..w).step_by(8) {
            let src_x = ((x + x8 + 4) << sx) as i64;
            let src_y = ((y + y8 + 4) << sy) as i64;
            let at =
                |a: i32, b: i32, c: i32| i64::from(a) * src_x + i64::from(b) * src_y + i64::from(c);
            let (x4, y4) = (at(p[2], p[3], p[0]) >> sx, at(p[4], p[5], p[1]) >> sy);
            // Further out, all samples are those of the edge.
            let near = |v: i64, last: i32| (v >> 16).clamp(-16, i64::from(last) + 16) as i32;
            let (ix4, sx4) = (near(x4, src.last_x), (x4 & 0xffff) as i32);
            let (iy4, sy4) = (near(y4, src.last_y), (y4 & 0xffff) as i32);
            let (samples, stride) = src.window(ix4 - 7, iy4 - 7, 16, 15, &mut scratch.window);
            for (out, row) in centered.iter_mut().zip(samples.chunks(stride)).take(15) {
                let row: &[S; 16] = row.first_chunk().expect("16 samples");
                *out = row.map(Lanes::centered);
            }
            let sh = sx4 - 7 * beta - 4 * alpha;
            let sv = sy4 - 4 * delta - 4 * gamma;
            if beta == 0 && gamma == 0 {
                let round0 = (1 << (d.round0 - 1), d.round0);
                warp_horizontal_same::<S>(&centered, sh, alpha, round0, &mut first);
                warp_vertical_same(&first, sv, delta, (round, shift), &mut rows);
            } else {
                warp_horizontal::<S>(&centered, sh, alpha, beta, d.round0, &mut columns);
                warp_vertical(&columns, sv, gamma, delta, (round, shift), &mut rows);
            }
            let out = &mut out[y8 * out_stride + x8..];
            K::put(&rows, d.max, out, out_stride);
        }
    }
}

/// The average of two `Raw` predictions, `w` values per row.
pub(crate) fn average<S: Sample>(
    a: &[i16],
    b: &[i16],
    w: usize,
    d: Depth,
    out: &mut [S],
    out_stride: usize,
) {
    // The blocks of a compound are at least 4 samples wide.
    match w {
        4 => average_w::<S, 4>(a, b, d, out, out_stride),
        8 => average_w::<S, 8>(a, b, d, out, out_stride),
        16 => average_w::<S, 16>(a, b, d, out, out_stride),
        32 => average_w::<S, 32>(a, b, d, out, out_stride),
        64 => average_w::<S, 64>(a, b, d, out, out_stride),
        _ => average_w::<S, 128>(a, b, d, out, out_stride),
    }
}

/// Out of line, or compilers merge the loops of all widths into one that knows none.
#[inline(never)]
fn average_w<S: Sample, const W: usize>(
    a: &[i16],
    b: &[i16],
    d: Depth,
    out: &mut [S],
    out_stride: usize,
) {
    let d = d.known::<S>();
    let round = (S::BIAS + (1 << (d.post - 1))) as i16;
    let ab = a.as_chunks::<W>().0.iter().zip(b.as_chunks::<W>().0);
    for (out, (a, b)) in out.chunks_mut(out_stride).zip(ab) {
        let out = out.first_chunk_mut::<W>().expect("a row");
        for i in 0..W {
            // The two rounds of a halving sum give those of the whole; what saturates is over `max`.
            let half = ((i32::from(a[i]) + i32::from(b[i])) >> 1) as i16;
            let v = half.saturating_add(round) >> d.post;
            out[i] = S::from_i16(v.max(0).min(d.max));
        }
    }
}

/// `COMPOUND_DISTANCE`: two `Raw` predictions with weights that add up to 16.
#[inline(never)]
pub(crate) fn weighted<S: Sample>(
    (a, b): (&[i16], &[i16]),
    (fwd, bck): (i32, i32),
    w: usize,
    d: Depth,
    out: &mut [S],
    out_stride: usize,
) {
    let d = d.known::<S>();
    let (fwd, bck, shift) = (fwd as i16, bck as i16, d.post + 4);
    let round = 16 * S::BIAS + (1 << (shift - 1));
    rows(a, b, w, out, out_stride, |_, a, b, out| {
        for ((out, &a), &b) in out.iter_mut().zip(a).zip(b) {
            let v = i32::from(a) * i32::from(fwd) + i32::from(b) * i32::from(bck);
            *out = S::from_i32_clamped((v + round) >> shift, i32::from(d.max));
        }
    });
}

/// The mask blend process (§7.11.3.14) of two `Raw` predictions, with a row of mask per row.
#[inline(never)]
pub(crate) fn masked<S: Sample>(
    (a, b): (&[i16], &[i16]),
    mask: &[u8],
    w: usize,
    d: Depth,
    out: &mut [S],
    out_stride: usize,
) {
    let d = d.known::<S>();
    let shift = d.post + 6;
    let round = 64 * S::BIAS + (1 << (shift - 1));
    rows(a, b, w, out, out_stride, |r, a, b, out| {
        let mask = &mask[r * w..][..w];
        for (((out, &a), &b), &m) in out.iter_mut().zip(a).zip(b).zip(mask) {
            let m = i16::from(m);
            let v = i32::from(a) * i32::from(m) + i32::from(b) * i32::from(64 - m);
            *out = S::from_i32_clamped((v + round) >> shift, i32::from(d.max));
        }
    });
}

#[inline(always)]
fn rows<S>(
    a: &[i16],
    b: &[i16],
    w: usize,
    out: &mut [S],
    out_stride: usize,
    f: impl Fn(usize, &[i16], &[i16], &mut [S]),
) {
    // Rows of a known length need no loop, or one without a remainder.
    macro_rules! widths {
        ($($w:literal)*) => {
            match w {
                $($w => {
                    let ab = a.as_chunks::<$w>().0.iter().zip(b.as_chunks::<$w>().0);
                    for (r, (out, (a, b))) in out.chunks_mut(out_stride).zip(ab).enumerate() {
                        f(r, a, b, out.first_chunk_mut::<$w>().expect("a row"));
                    }
                })*
                _ => {
                    let ab = a.chunks_exact(w).zip(b.chunks_exact(w));
                    for (r, (out, (a, b))) in out.chunks_mut(out_stride).zip(ab).enumerate() {
                        f(r, a, b, &mut out[..w]);
                    }
                }
            }
        };
    }
    widths!(4 8 16 32 64 128);
}

/// `(m * out + (64 - m) * pred + 32) >> 6`, the blend of inter-intra and overlapped prediction.
#[inline(always)]
pub(crate) fn blend<S: Sample>(out: &mut [S], pred: &[S], mask: impl Iterator<Item = u8>) {
    for ((out, &p), m) in out.iter_mut().zip(pred).zip(mask) {
        // 64 * 4095 fits in the 16 bits of 10-bit samples only: 12-bit ones need 18.
        let v = i32::from(m) * out.to_i32() + i32::from(64 - m) * p.to_i32();
        *out = S::from_i32((v + 32) >> 6);
    }
}

/// The difference weight mask process (§7.11.3.12) of two `Raw` predictions.
pub(crate) fn difference_mask(
    a: &[i16],
    b: &[i16],
    bit_depth: u32,
    post: u32,
    inverse: bool,
    mask: &mut Vec<u8>,
) {
    // `Round2( diff, BitDepth - 8 + InterPostRound ) / 16`: the bias cancels out.
    let shift = bit_depth - 8 + post;
    mask.clear();
    mask.extend(a.iter().zip(b).map(|(a, b)| {
        let diff = a.abs_diff(*b).saturating_add(1 << (shift - 1)) >> (shift + 4);
        let m = (38 + diff).min(64) as u8;
        if inverse { 64 - m } else { m }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::predict::block_inter_into;

    fn random(seed: &mut u32, n: u32) -> u32 {
        *seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (*seed >> 8) % n
    }

    /// Planes that push the filters to their limits: noise, extremes in every pattern the taps
    /// can meet, and flat ones.
    fn plane<S: Sample>(seed: &mut u32, kind: u32, len: usize, max: i32) -> Vec<S> {
        let pattern = random(seed, 1 << 16);
        (0..len)
            .map(|i| {
                S::from_i32(match kind {
                    0 => random(seed, max as u32 + 1) as i32,
                    1 => max * random(seed, 2) as i32,
                    // Columns, then rows: 71 samples per row.
                    2 => max * (pattern >> (i % 71 % 8) & 1) as i32,
                    3 => max * (pattern >> (i / 71 % 8) & 1) as i32,
                    4 => max * ((pattern >> (i % 71 % 8) ^ pattern >> (8 + i / 71 % 8)) & 1) as i32,
                    _ => max,
                })
            })
            .collect()
    }

    /// The 50 rows of 71 samples in one band, or in several. What is in their lead line is not read.
    fn bands<S: Sample>(data: &[S], round: u32) -> (Vec<OnceLock<SamplePlanes>>, u32) {
        let band_log2 = [31, 5, 4][round as usize % 3];
        let band = |(i, rows): (usize, &[S])| {
            let lead = vec![S::from_i32(1); if i > 0 { 71 } else { 0 }];
            OnceLock::from(S::into_sample_planes(vec![[&lead, rows].concat()]))
        };
        let rows = data.chunks((71usize << band_log2).min(data.len()));
        (rows.enumerate().map(band).collect(), band_log2)
    }

    fn check_translate<S: Sample + std::fmt::Debug>(bit_depth: u32) {
        let mut seed = 9u32;
        let d = Depth::new(bit_depth);
        let max = i32::from(d.max);
        let (mut scratch, mut tmp, mut want) = (Scratch::default(), Vec::new(), Vec::new());
        for round in 0..12_000 {
            let data = plane::<S>(&mut seed, round % 6, 71 * 50, max);
            let (bands, band_log2) = bands(&data, round / 6);
            let src = RefPlane {
                bands: &bands,
                band_log2,
                plane: 0,
                stride: 71,
                last_x: 70,
                last_y: 49,
            };
            let (w, h) = (2 << random(&mut seed, 5), 2 << random(&mut seed, 5));
            let mut at = |last: i32| {
                let whole = random(&mut seed, last as u32 + 120) as i32 - 60;
                let part = random(&mut seed, 16) as i32 * i32::from(random(&mut seed, 3) > 0);
                (whole << 10) + (part << 6) + 32
            };
            let (x, y) = (at(70), at(49));
            let filters = [random(&mut seed, 4) as u8, random(&mut seed, 4) as u8];
            let mut spec = |round1: u32| {
                block_inter_into(
                    &data,
                    71,
                    70,
                    49,
                    x,
                    y,
                    1024,
                    1024,
                    w,
                    h,
                    filters.map(usize::from),
                    [d.round0, round1],
                    &mut tmp,
                    &mut want,
                );
                want[..w * h].to_vec()
            };
            let case = format!("{w}x{h} at {x},{y} filters {filters:?} round {round}");
            let mut pixels = vec![S::ZERO; w * h];
            translate::<S, Pixels>(
                &src,
                (x, y),
                (w, h),
                filters,
                d,
                &mut pixels,
                w,
                &mut scratch,
            );
            let want: Vec<i32> = spec(14 - d.round0)
                .iter()
                .map(|v| *v.clamp(&0, &max))
                .collect();
            let got: Vec<i32> = pixels.iter().map(|v| v.to_i32()).collect();
            assert_eq!(got, want, "pixels {case}");
            // Compounds need blocks of 8x8, which 4:2:0 makes 4 wide.
            if w < 4 {
                continue;
            }
            let mut raw = vec![0; w * h];
            translate::<S, Raw>(&src, (x, y), (w, h), filters, d, &mut raw, w, &mut scratch);
            let got: Vec<i32> = raw.iter().map(|&v| i32::from(v) + S::BIAS).collect();
            assert_eq!(got, spec(7), "raw {case}");
        }
    }

    #[test]
    fn translate_matches_the_spec() {
        std::thread::scope(|s| {
            s.spawn(|| check_translate::<u8>(8));
            s.spawn(|| check_translate::<u16>(10));
            s.spawn(|| check_translate::<u16>(12));
        });
    }

    /// The block warp process as §7.11.3.5 writes it, for one 8×8 block.
    fn spec_warp<S: Sample>(
        data: &[S],
        src: &RefPlane<'_>,
        (x, y): (usize, usize),
        p: &[i32; 6],
        [alpha, beta, gamma, delta]: [i32; 4],
        rounds: [u32; 2],
    ) -> Vec<i32> {
        let round2 = |v: i32, n: u32| (v + (1 << (n - 1))) >> n;
        let (src_x, src_y) = (x as i64 + 4, y as i64 + 4);
        let at =
            |a: i32, b: i32, c: i32| i64::from(a) * src_x + i64::from(b) * src_y + i64::from(c);
        let (x4, y4) = (at(p[2], p[3], p[0]), at(p[4], p[5], p[1]));
        let filter = |s: i32| WARPED_FILTERS[(round2(s, 10) + 64) as usize].map(i32::from);
        let mut inter = [[0i32; 8]; 15];
        for i1 in -7i32..8 {
            for i2 in -4i32..4 {
                let taps = filter((x4 & 0xffff) as i32 + alpha * i2 + beta * i1);
                let row = ((y4 >> 16) + i64::from(i1)).clamp(0, i64::from(src.last_y)) as usize;
                let sum = (0..8)
                    .map(|t| {
                        let column = (x4 >> 16) + i64::from(i2) - 3 + t as i64;
                        let column = column.clamp(0, i64::from(src.last_x)) as usize;
                        taps[t] * data[row * src.stride + column].to_i32()
                    })
                    .sum();
                inter[(i1 + 7) as usize][(i2 + 4) as usize] = round2(sum, rounds[0]);
            }
        }
        let mut out = Vec::new();
        for i1 in -4i32..4 {
            for i2 in -4i32..4 {
                let taps = filter((y4 & 0xffff) as i32 + gamma * i2 + delta * i1);
                let sum = (0..8)
                    .map(|t| taps[t] * inter[(i1 + 4) as usize + t][(i2 + 4) as usize])
                    .sum();
                out.push(round2(sum, rounds[1]));
            }
        }
        out
    }

    fn check_warp<S: Sample>(bit_depth: u32) {
        let mut seed = 5u32;
        let d = Depth::new(bit_depth);
        let max = i32::from(d.max);
        let mut scratch = Scratch::default();
        for round in 0..6_000 {
            let data = plane::<S>(&mut seed, round % 6, 71 * 50, max);
            let (bands, band_log2) = bands(&data, round / 6);
            let src = RefPlane {
                bands: &bands,
                band_log2,
                plane: 0,
                stride: 71,
                last_x: 70,
                last_y: 49,
            };
            // Shears the setup process accepts.
            let mut within = |n: i32| random(&mut seed, 2 * n as u32 + 1) as i32 - n;
            let mut shear = [within(127), within(64), within(127), within(127)].map(|v| v * 64);
            if round / 6 % 2 == 0 {
                // The same filters in all rows, then in all columns.
                (shear[1], shear[2]) = (0, 0);
            }
            let p = [
                within(1 << 22),
                within(1 << 22),
                (1 << 16) + within(1 << 13),
                within(1 << 13),
                within(1 << 13),
                (1 << 16) + within(1 << 13),
            ];
            let at = (8 * (round as usize % 8), 8 * (round as usize / 8 % 5));
            let mut pixels = [S::ZERO; 64];
            warp::<S, Pixels>(
                &src,
                (0, 0),
                at,
                (8, 8),
                &p,
                shear,
                d,
                &mut pixels,
                8,
                &mut scratch,
            );
            let want = spec_warp(&data, &src, at, &p, shear, [d.round0, 14 - d.round0]);
            let want: Vec<i32> = want.iter().map(|v| *v.clamp(&0, &max)).collect();
            assert_eq!(pixels.map(|v| v.to_i32())[..], want[..], "round {round}");
            let mut raw = [0; 64];
            warp::<S, Raw>(
                &src,
                (0, 0),
                at,
                (8, 8),
                &p,
                shear,
                d,
                &mut raw,
                8,
                &mut scratch,
            );
            let want = spec_warp(&data, &src, at, &p, shear, [d.round0, 7]);
            let got = raw.map(|v| i32::from(v) + S::BIAS);
            assert_eq!(got[..], want[..], "raw, round {round}");
        }
    }

    #[test]
    fn warp_matches_the_spec() {
        check_warp::<u8>(8);
        check_warp::<u16>(10);
        check_warp::<u16>(12);
    }

    /// The blends against their formulas, over the whole range two filters can give.
    #[test]
    fn blends_match_the_spec() {
        fn check<S: Sample>(bit_depth: u32) {
            let mut seed = 3u32;
            let d = Depth::new(bit_depth);
            let max = i32::from(d.max);
            let round2 = |v: i32, n: u32| (v + (1 << (n - 1))) >> n;
            // -20588 to 36956 for deep samples, less for 8 bits.
            let (low, high) = if bit_depth == 8 {
                (-5200, 9300)
            } else {
                (-20588, 36956)
            };
            for round in 0..500 {
                let mut value = || match (round % 3, random(&mut seed, 2)) {
                    (0, 0) => low,
                    (0, _) => high,
                    _ => low + random(&mut seed, (high - low + 1) as u32) as i32,
                };
                let (a, b): (Vec<i32>, Vec<i32>) = (0..256).map(|_| (value(), value())).unzip();
                let raw = |v: &[i32]| -> Vec<i16> {
                    v.iter()
                        .map(|v| i16::try_from(v - S::BIAS).expect("fits"))
                        .collect()
                };
                let (ra, rb) = (raw(&a), raw(&b));
                let check = |out: &[S], f: &dyn Fn(usize, i32, i32) -> i32| {
                    for (i, out) in out.iter().enumerate() {
                        assert_eq!(out.to_i32(), f(i, a[i], b[i]).clamp(0, max));
                    }
                };
                let mut out = vec![S::ZERO; 256];
                average(&ra, &rb, 16, d, &mut out, 16);
                check(&out, &|_, a, b| round2(a + b, d.post + 1));
                for (fwd, bck) in [(9, 7), (13, 3), (4, 12)] {
                    weighted((&ra, &rb), (fwd, bck), 16, d, &mut out, 16);
                    check(&out, &|_, a, b| round2(fwd * a + bck * b, d.post + 4));
                }
                let mask: Vec<u8> = (0..256).map(|i| (i % 65) as u8).collect();
                masked((&ra, &rb), &mask, 16, d, &mut out, 16);
                check(&out, &|i, a, b| {
                    let m = i32::from(mask[i]);
                    round2(m * a + (64 - m) * b, 6 + d.post)
                });
                let mut got = Vec::new();
                for inverse in [false, true] {
                    difference_mask(&ra, &rb, bit_depth, d.post, inverse, &mut got);
                    for (i, &m) in got.iter().enumerate() {
                        let diff = round2((a[i] - b[i]).abs(), bit_depth - 8 + d.post);
                        let want = (38 + diff / 16).clamp(0, 64);
                        assert_eq!(i32::from(m), if inverse { 64 - want } else { want });
                    }
                }
            }
        }
        check::<u8>(8);
        check::<u16>(10);
        check::<u16>(12);
    }
}
