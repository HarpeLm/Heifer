//! Intra prediction (AV1 §7.11.2): predicts a transform block from the reconstructed samples
//! above and to its left. Also the block inter prediction of §7.11.3.4, which intra block copy
//! uses on the frame being decoded.

use std::ops::{Add, BitAnd, BitOr, Mul, Not, Shr};

use crate::spec_tables::{
    DR_INTRA_DERIVATIVE, INTRA_EDGE_KERNEL, INTRA_FILTER_TAPS, MODE_TO_ANGLE, SM_WEIGHTS_TX_4X4,
    SM_WEIGHTS_TX_8X8, SM_WEIGHTS_TX_16X16, SM_WEIGHTS_TX_32X32, SM_WEIGHTS_TX_64X64,
    SUBPEL_FILTERS,
};

/// `DC_PRED`.
pub const DC_PRED: u8 = 0;
/// `V_PRED`, the first directional mode.
pub const V_PRED: u8 = 1;
/// `D67_PRED`, the last directional mode.
pub const D67_PRED: u8 = 8;
/// `SMOOTH_PRED`.
pub const SMOOTH_PRED: u8 = 9;
/// `SMOOTH_V_PRED`.
pub const SMOOTH_V_PRED: u8 = 10;
/// `SMOOTH_H_PRED`.
pub const SMOOTH_H_PRED: u8 = 11;

/// `is_directional_mode()`.
pub fn is_directional(mode: u8) -> bool {
    (V_PRED..=D67_PRED).contains(&mode)
}

mod private {
    pub trait Sealed {}
    impl Sealed for u8 {}
    impl Sealed for u16 {}
}

/// Sample storage type for decoded AV1 planes (`u8` for 8-bit, `u16` for 10/12-bit).
pub trait Sample:
    private::Sealed
    + Copy
    + Ord
    + Default
    + Into<i32>
    + Add<Output = Self>
    + Mul<Output = Self>
    + BitAnd<Output = Self>
    + BitOr<Output = Self>
    + Not<Output = Self>
    + Shr<u32, Output = Self>
    + Send
    + Sync
    + crate::motion::Lanes
    + 'static
{
    const ZERO: Self;
    fn to_i32(self) -> i32;
    fn to_i16(self) -> i16;
    fn to_u16(self) -> u16;
    fn from_i32(v: i32) -> Self;
    fn from_i16(v: i16) -> Self;
    fn from_u16(v: u16) -> Self;
    fn from_i32_clamped(v: i32, max: i32) -> Self;
    fn saturating_add(self, other: Self) -> Self;
    fn saturating_sub(self, other: Self) -> Self;
    fn abs_diff(self, other: Self) -> Self;
    fn into_sample_planes(planes: Vec<Vec<Self>>) -> crate::decode::SamplePlanes;
    /// The planes, if their samples have this type.
    fn planes(planes: &crate::decode::SamplePlanes) -> Option<&[Vec<Self>]>;
}

impl Sample for u8 {
    const ZERO: Self = 0;
    #[inline(always)]
    fn to_i32(self) -> i32 {
        i32::from(self)
    }
    #[inline(always)]
    fn to_i16(self) -> i16 {
        i16::from(self)
    }
    #[inline(always)]
    fn to_u16(self) -> u16 {
        u16::from(self)
    }
    #[inline(always)]
    fn from_i32(v: i32) -> Self {
        v as u8
    }
    #[inline(always)]
    fn from_i16(v: i16) -> Self {
        v as u8
    }
    #[inline(always)]
    fn from_u16(v: u16) -> Self {
        v as u8
    }
    #[inline(always)]
    fn from_i32_clamped(v: i32, max: i32) -> Self {
        v.clamp(0, max) as u8
    }
    #[inline(always)]
    fn saturating_add(self, other: Self) -> Self {
        self.saturating_add(other)
    }
    #[inline(always)]
    fn saturating_sub(self, other: Self) -> Self {
        self.saturating_sub(other)
    }
    #[inline(always)]
    fn abs_diff(self, other: Self) -> Self {
        self.abs_diff(other)
    }
    #[inline(always)]
    fn into_sample_planes(planes: Vec<Vec<Self>>) -> crate::decode::SamplePlanes {
        crate::decode::SamplePlanes::U8(planes)
    }
    #[inline(always)]
    fn planes(planes: &crate::decode::SamplePlanes) -> Option<&[Vec<Self>]> {
        match planes {
            crate::decode::SamplePlanes::U8(planes) => Some(planes),
            _ => None,
        }
    }
}

impl Sample for u16 {
    const ZERO: Self = 0;
    #[inline(always)]
    fn to_i32(self) -> i32 {
        i32::from(self)
    }
    #[inline(always)]
    fn to_i16(self) -> i16 {
        self as i16
    }
    #[inline(always)]
    fn to_u16(self) -> u16 {
        self
    }
    #[inline(always)]
    fn from_i32(v: i32) -> Self {
        v as u16
    }
    #[inline(always)]
    fn from_i16(v: i16) -> Self {
        v as u16
    }
    #[inline(always)]
    fn from_u16(v: u16) -> Self {
        v
    }
    #[inline(always)]
    fn from_i32_clamped(v: i32, max: i32) -> Self {
        v.clamp(0, max) as u16
    }
    #[inline(always)]
    fn saturating_add(self, other: Self) -> Self {
        self.saturating_add(other)
    }
    #[inline(always)]
    fn saturating_sub(self, other: Self) -> Self {
        self.saturating_sub(other)
    }
    #[inline(always)]
    fn abs_diff(self, other: Self) -> Self {
        self.abs_diff(other)
    }
    #[inline(always)]
    fn into_sample_planes(planes: Vec<Vec<Self>>) -> crate::decode::SamplePlanes {
        crate::decode::SamplePlanes::U16(planes)
    }
    #[inline(always)]
    fn planes(planes: &crate::decode::SamplePlanes) -> Option<&[Vec<Self>]> {
        match planes {
            crate::decode::SamplePlanes::U16(planes) => Some(planes),
            _ => None,
        }
    }
}

/// One plane of the frame being decoded.
#[derive(Clone)]
pub struct Plane<S: Sample = u16> {
    /// Samples, row by row.
    pub data: Vec<S>,
    /// Samples per row of `data`.
    pub stride: usize,
    /// Frame position of the first sample: not 0 in the planes of one tile.
    pub x0: usize,
    /// Frame row of the first sample.
    pub y0: usize,
}

impl<S: Sample> Plane<S> {
    /// Index in `data` of the sample at frame position (`x`, `y`).
    pub fn idx(&self, x: usize, y: usize) -> usize {
        (y - self.y0) * self.stride + x - self.x0
    }

    /// The sample at frame position (`x`, `y`).
    pub fn at(&self, x: usize, y: usize) -> i32 {
        self.data[self.idx(x, y)].to_i32()
    }

    /// Sets the sample at frame position (`x`, `y`).
    pub fn set(&mut self, x: usize, y: usize, v: i32) {
        let i = self.idx(x, y);
        self.data[i] = S::from_i32(v);
    }
}

/// Everything about a transform block that intra prediction needs.
pub struct IntraBlock {
    /// Top left sample of the block.
    pub x: usize,
    /// Top row of the block.
    pub y: usize,
    /// log2 of the width.
    pub log2w: u32,
    /// log2 of the height.
    pub log2h: u32,
    /// `haveLeft`.
    pub have_left: bool,
    /// `haveAbove`.
    pub have_above: bool,
    /// `haveAboveRight`.
    pub have_above_right: bool,
    /// `haveBelowLeft`.
    pub have_below_left: bool,
    /// The intra prediction mode (`DC_PRED` to `PAETH_PRED`).
    pub mode: u8,
    /// `AngleDeltaY` or `AngleDeltaUV`.
    pub angle_delta: i32,
    /// `filter_intra_mode` when the recursive filter applies (luma with `use_filter_intra`).
    pub filter_intra_mode: Option<u8>,
    /// `enable_intra_edge_filter`.
    pub edge_filter: bool,
    /// `get_filter_type()`: a neighbouring block uses a smooth mode.
    pub smooth_neighbour: bool,
    /// Largest valid coordinates of the plane (`maxX`, `maxY`).
    pub max_x: usize,
    /// See `max_x`.
    pub max_y: usize,
    /// Bits per sample.
    pub bit_depth: u32,
}

/// Room before index 0 of the edge arrays: upsampling writes down to index -2.
const OFF: usize = 16;
const EDGE: usize = OFF + 2 * 128 + 16;

fn round2(x: i32, n: u32) -> i32 {
    if n == 0 { x } else { (x + (1 << (n - 1))) >> n }
}

fn sm_weights(log2: u32) -> &'static [u8] {
    match log2 {
        2 => &SM_WEIGHTS_TX_4X4,
        3 => &SM_WEIGHTS_TX_8X8,
        4 => &SM_WEIGHTS_TX_16X16,
        5 => &SM_WEIGHTS_TX_32X32,
        _ => &SM_WEIGHTS_TX_64X64,
    }
}

/// Working memory of the intra prediction process, kept between blocks.
pub struct Scratch {
    above: [i32; EDGE],
    left: [i32; EDGE],
    pred: [i32; 64 * 64],
}

impl Scratch {
    /// Zeroed working memory.
    pub fn new() -> Box<Self> {
        Box::new(Scratch {
            above: [0; EDGE],
            left: [0; EDGE],
            pred: [0; 64 * 64],
        })
    }
}

/// `slice.fill( v )`, without the call to `memset` for the sizes that blocks have: it costs more
/// than the few bytes to write.
#[inline(always)]
pub(crate) fn fill<T: Copy>(slice: &mut [T], v: T) {
    #[inline(always)]
    fn exactly<const N: usize, T: Copy>(slice: &mut [T], v: T) {
        *slice.first_chunk_mut().expect("N items") = [v; N];
    }
    match slice.len() {
        1 => exactly::<1, T>(slice, v),
        2 => exactly::<2, T>(slice, v),
        4 => exactly::<4, T>(slice, v),
        8 => exactly::<8, T>(slice, v),
        16 => exactly::<16, T>(slice, v),
        32 => exactly::<32, T>(slice, v),
        _ => slice.fill(v),
    }
}

/// [`fill`] of `h` rows of `w` items from `start`, in an array whose rows are `stride` items
/// apart: the units of a block. The size is matched once for all the rows.
#[inline(always)]
pub(crate) fn fill_rect<T: Copy>(
    units: &mut [T],
    start: usize,
    stride: usize,
    (w, h): (usize, usize),
    v: T,
) {
    #[inline(always)]
    fn rows<const N: usize, T: Copy>(units: &mut [T], start: usize, stride: usize, h: usize, v: T) {
        for row in 0..h {
            *units[start + row * stride..]
                .first_chunk_mut()
                .expect("N items") = [v; N];
        }
    }
    match w {
        1 => rows::<1, T>(units, start, stride, h, v),
        2 => rows::<2, T>(units, start, stride, h, v),
        4 => rows::<4, T>(units, start, stride, h, v),
        8 => rows::<8, T>(units, start, stride, h, v),
        16 => rows::<16, T>(units, start, stride, h, v),
        32 => rows::<32, T>(units, start, stride, h, v),
        _ => (0..h).for_each(|row| units[start + row * stride..][..w].fill(v)),
    }
}

/// Fills `edge` with `samples`, the last one repeated past their end.
fn fill_edge<'a, S: Sample>(edge: &mut [i32], samples: impl Iterator<Item = &'a S>) {
    let (mut last, mut n) = (0, 0);
    for (e, &v) in edge.iter_mut().zip(samples) {
        last = v.to_i32();
        *e = last;
        n += 1;
    }
    edge[n..].fill(last);
}

/// The intra prediction process: writes the predicted block into `plane`.
pub fn predict_intra<S: Sample>(plane: &mut Plane<S>, b: &IntraBlock, scratch: &mut Scratch) {
    let (w, h) = (1usize << b.log2w, 1usize << b.log2h);
    let (x, y) = (b.x, b.y);
    let base_value = 1i32 << (b.bit_depth - 1);

    // Direct sample-domain fast paths for DC_PRED, V_PRED, and H_PRED (angle_delta == 0):
    // neither reads the perpendicular/extended edge, runs edge_filter/upsample, nor needs i32 scratch.
    if b.filter_intra_mode.is_none() {
        if b.mode == DC_PRED {
            let max = (1i32 << b.bit_depth) - 1;
            let above_sum = if b.have_above {
                let n = w.min(b.max_x + 1 - x);
                let row = &plane.data[plane.idx(x, y - 1)..][..n];
                let mut s: i32 = row.iter().map(|v| v.to_i32()).sum();
                if n < w {
                    s += (w - n) as i32 * row[n - 1].to_i32();
                }
                s
            } else {
                0
            };
            let left_sum = if b.have_left {
                let n = h.min(b.max_y + 1 - y);
                let mut s = 0i32;
                let mut last = 0i32;
                for v in plane.data[plane.idx(x - 1, y)..]
                    .iter()
                    .step_by(plane.stride)
                    .take(n)
                {
                    last = v.to_i32();
                    s += last;
                }
                if n < h {
                    s += (h - n) as i32 * last;
                }
                s
            } else {
                0
            };
            let avg = S::from_i32(match (b.have_left, b.have_above) {
                (true, true) => (left_sum + above_sum + ((w + h) as i32 >> 1)) / (w + h) as i32,
                (true, false) => ((left_sum + (h as i32 >> 1)) >> b.log2h).clamp(0, max),
                (false, true) => ((above_sum + (w as i32 >> 1)) >> b.log2w).clamp(0, max),
                (false, false) => base_value,
            });
            let start = plane.idx(x, y);
            fill_rect(&mut plane.data, start, plane.stride, (w, h), avg);
            return;
        }
        if b.angle_delta == 0 {
            if b.mode == 1 {
                let mut row = [S::from_i32(0); 64];
                let dst = &mut row[..w];
                match (b.have_above, b.have_left) {
                    (false, true) => dst.fill(S::from_i32(plane.at(x - 1, y))),
                    (false, false) => dst.fill(S::from_i32(base_value - 1)),
                    _ => {
                        let n = w.min(b.max_x + 1 - x);
                        let src = &plane.data[plane.idx(x, y - 1)..][..n];
                        dst[..n].copy_from_slice(src);
                        if n < w {
                            dst[n..].fill(src[n - 1]);
                        }
                    }
                }
                for i in 0..h {
                    let start = plane.idx(x, y + i);
                    plane.data[start..][..w].copy_from_slice(dst);
                }
                return;
            }
            if b.mode == 2 {
                match (b.have_left, b.have_above) {
                    (false, true) => {
                        let (v, start) = (S::from_i32(plane.at(x, y - 1)), plane.idx(x, y));
                        fill_rect(&mut plane.data, start, plane.stride, (w, h), v);
                    }
                    (false, false) => {
                        let (v, start) = (S::from_i32(base_value + 1), plane.idx(x, y));
                        fill_rect(&mut plane.data, start, plane.stride, (w, h), v);
                    }
                    _ => {
                        let n = h.min(b.max_y + 1 - y);
                        let last_val = plane.data[plane.idx(x - 1, y + n - 1)];
                        for i in 0..n {
                            let v = plane.data[plane.idx(x - 1, y + i)];
                            let start = plane.idx(x, y + i);
                            fill(&mut plane.data[start..][..w], v);
                        }
                        for i in n..h {
                            let start = plane.idx(x, y + i);
                            fill(&mut plane.data[start..][..w], last_val);
                        }
                    }
                }
                return;
            }
        }
    }

    let Scratch { above, left, pred } = scratch;
    // The samples of each edge that the mode reads: only directional modes read past the
    // block's sides, below 90 degrees only above it, past 180 only on its left.
    let past = b.filter_intra_mode.is_none() && is_directional(b.mode);
    let (above_len, left_len) = if past {
        match i32::from(MODE_TO_ANGLE[usize::from(b.mode)]) + b.angle_delta * 3 {
            ..90 => (w + h, 0),
            181.. => (0, w + h),
            _ => (w, h),
        }
    } else {
        (w, h)
    };
    if above_len > 0 {
        let edge = &mut above[OFF..][..above_len];
        match (b.have_above, b.have_left) {
            (false, true) => edge.fill(plane.at(x - 1, y)),
            (false, false) => edge.fill(base_value - 1),
            _ => {
                let available = if b.have_above_right { 2 * w } else { w };
                let n = available.min(b.max_x + 1 - x);
                fill_edge(edge, plane.data[plane.idx(x, y - 1)..][..n].iter());
            }
        }
    }
    if left_len > 0 {
        let edge = &mut left[OFF..][..left_len];
        match (b.have_left, b.have_above) {
            (false, true) => edge.fill(plane.at(x, y - 1)),
            (false, false) => edge.fill(base_value + 1),
            _ => {
                let available = if b.have_below_left { 2 * h } else { h };
                let n = available.min(b.max_y + 1 - y);
                let column = plane.data[plane.idx(x - 1, y)..].iter();
                fill_edge(edge, column.step_by(plane.stride).take(n));
            }
        }
    }
    let corner = match (b.have_above, b.have_left) {
        (true, true) => plane.at(x - 1, y - 1),
        (true, false) => plane.at(x, y - 1),
        (false, true) => plane.at(x - 1, y),
        (false, false) => base_value,
    };
    above[OFF - 1] = corner;
    left[OFF - 1] = corner;

    let max = (1i32 << b.bit_depth) - 1;
    let pred = &mut pred[..w * h];
    let start = plane.idx(x, y);
    if let Some(mode) = b.filter_intra_mode {
        recursive(pred, above, left, w, h, usize::from(mode), max);
    } else if is_directional(b.mode) {
        directional(pred, above, left, b, w, h, max);
    } else {
        let out = &mut plane.data[start..];
        let (above, left, stride) = (&above[OFF - 1..], &left[OFF..][..h], plane.stride);
        match b.log2w {
            2 => smooth_or_paeth::<4, S>(out, stride, above, left, b),
            3 => smooth_or_paeth::<8, S>(out, stride, above, left, b),
            4 => smooth_or_paeth::<16, S>(out, stride, above, left, b),
            5 => smooth_or_paeth::<32, S>(out, stride, above, left, b),
            _ => smooth_or_paeth::<64, S>(out, stride, above, left, b),
        }
        return;
    }
    for (i, pred_row) in pred.chunks_exact(w).enumerate() {
        let start = plane.idx(x, y + i);
        let dst = &mut plane.data[start..][..w];
        for (d, &s) in dst.iter_mut().zip(pred_row) {
            *d = S::from_i32(s);
        }
    }
}

/// The smooth prediction processes and Paeth's, on `W` columns: `above` starts at the corner.
#[inline(never)]
fn smooth_or_paeth<const W: usize, S: Sample>(
    out: &mut [S],
    stride: usize,
    above: &[i32],
    left: &[i32],
    b: &IntraBlock,
) {
    let corner = above[0] as u16;
    let top: [u16; W] = std::array::from_fn(|j| above[1 + j] as u16);
    let (bottom, right) = (left[left.len() - 1] as u16, top[W - 1]);
    let wx: &[u8; W] = sm_weights(b.log2w).first_chunk().expect("W weights");
    let wx = wx.map(u16::from);
    let wy = sm_weights(b.log2h);
    let rows = out.chunks_mut(stride).zip(left).zip(wy);
    for ((row, &left), &wy) in rows {
        let row: &mut [S; W] = row.first_chunk_mut().expect("W samples");
        let (left, wy) = (left as u16, u16::from(wy));
        // In 8-bit pictures, the sums below have 16 bits.
        match (b.mode, b.bit_depth) {
            (SMOOTH_PRED, 8) => {
                for j in 0..W {
                    let vertical = wy * top[j] + (256 - wy) * bottom;
                    let horizontal = wx[j] * left + (256 - wx[j]) * right;
                    let half = ((u32::from(vertical) + u32::from(horizontal)) >> 1) as u16;
                    row[j] = S::from_i16(((half + 128) >> 8) as i16);
                }
            }
            (SMOOTH_V_PRED, 8) => {
                for j in 0..W {
                    row[j] = S::from_i16(((wy * top[j] + (256 - wy) * bottom + 128) >> 8) as i16);
                }
            }
            (SMOOTH_H_PRED, 8) => {
                for j in 0..W {
                    let sum = wx[j] * left + (256 - wx[j]) * right;
                    row[j] = S::from_i16(((sum + 128) >> 8) as i16);
                }
            }
            (SMOOTH_PRED | SMOOTH_V_PRED | SMOOTH_H_PRED, _) => {
                let blend = |w: u16, a: u16, b: u16| {
                    u32::from(w) * u32::from(a) + u32::from(256 - w) * u32::from(b)
                };
                for j in 0..W {
                    let vertical = blend(wy, top[j], bottom);
                    let horizontal = blend(wx[j], left, right);
                    row[j] = S::from_i32(match b.mode {
                        SMOOTH_PRED => (vertical + horizontal + 256) >> 9,
                        SMOOTH_V_PRED => (vertical + 128) >> 8,
                        _ => (horizontal + 128) >> 8,
                    } as i32);
                }
            }
            _ => {
                // PAETH_PRED: the basic intra prediction process.
                for j in 0..W {
                    let (top, left, corner) = (top[j] as i16, left as i16, corner as i16);
                    let p_left = (top - corner).abs();
                    let p_top = (left - corner).abs();
                    let p_corner = (top - corner + left - corner).abs();
                    let other = if p_top <= p_corner { top } else { corner };
                    let first = (p_left <= p_top) & (p_left <= p_corner);
                    row[j] = S::from_i16(if first { left } else { other });
                }
            }
        }
    }
}

/// The recursive intra prediction process (filter intra).
fn recursive(
    pred: &mut [i32],
    above: &[i32],
    left: &[i32],
    w: usize,
    h: usize,
    mode: usize,
    max: i32,
) {
    // The taps of each neighbour, on the 8 samples of a 4×2 block.
    let taps: [[i32; 8]; 7] =
        std::array::from_fn(|i| std::array::from_fn(|k| i32::from(INTRA_FILTER_TAPS[mode][k][i])));
    let mut top = [0; 33];
    top[..=w].copy_from_slice(&above[OFF - 1..][..=w]);
    for (i2, rows) in pred.chunks_exact_mut(2 * w).take(h >> 1).enumerate() {
        let (row0, row1) = rows.split_at_mut(w);
        let sides = &left[OFF + (i2 << 1)..][..2];
        let mut side = [sides[0], sides[1]];
        let blocks = row0.as_chunks_mut::<4>().0.iter_mut();
        for (j4, (out0, out1)) in blocks.zip(row1.as_chunks_mut::<4>().0).enumerate() {
            let p: &[i32; 5] = top[j4 << 2..].first_chunk().expect("5 samples above");
            let p = [p[0], p[1], p[2], p[3], p[4], side[0], side[1]];
            let mut sum = [0; 8];
            for (taps, p) in taps.iter().zip(p) {
                for (sum, tap) in sum.iter_mut().zip(taps) {
                    *sum += tap * p;
                }
            }
            // Round2Signed( pr, INTRA_FILTER_SCALE_BITS ): the negative ones are clamped to 0.
            let v = sum.map(|pr| round2(pr, 4).max(0).min(max));
            out0.copy_from_slice(&v[..4]);
            out1.copy_from_slice(&v[4..]);
            side = [v[3], v[7]];
        }
        top[0] = sides[1];
        top[1..=w].copy_from_slice(row1);
    }
}

/// The intra edge filter strength selection process.
fn edge_strength(w: usize, h: usize, filter_type: bool, delta: i32) -> usize {
    let d = delta.abs();
    let wh = w + h;
    if !filter_type {
        match wh {
            ..=8 => usize::from(d >= 56),
            9..=16 => usize::from(d >= 40),
            17..=24 => usize::from(d >= 8) + usize::from(d >= 16) + usize::from(d >= 32),
            25..=32 => 1 + usize::from(d >= 4) + usize::from(d >= 32),
            _ => 3,
        }
    } else {
        match wh {
            ..=8 => usize::from(d >= 40) + usize::from(d >= 64),
            9..=16 => usize::from(d >= 20) + usize::from(d >= 48),
            17..=24 => 3 * usize::from(d >= 4),
            _ => 3,
        }
    }
}

/// The intra edge upsample selection process.
fn use_upsample(w: usize, h: usize, filter_type: bool, delta: i32) -> bool {
    let d = delta.abs();
    if d <= 0 || d >= 40 {
        false
    } else if !filter_type {
        w + h <= 16
    } else {
        w + h <= 8
    }
}

/// The intra edge filter process on `buf` (indices -1 and up), `sz` samples.
fn edge_filter(buf: &mut [i32], sz: usize, strength: usize) {
    if strength == 0 {
        return;
    }
    let kernel = INTRA_EDGE_KERNEL[strength - 1].map(i32::from);
    let edge = &mut buf[OFF - 1..][..sz];
    // The samples before i, as they were.
    let (mut before2, mut before) = (edge[0], edge[0]);
    for i in 1..sz {
        let at = edge[i];
        let (after, after2) = (edge[(i + 1).min(sz - 1)], edge[(i + 2).min(sz - 1)]);
        let s = kernel[0] * (before2 + after2) + kernel[1] * (before + after) + kernel[2] * at;
        edge[i] = (s + 8) >> 4;
        (before2, before) = (before, at);
    }
}

/// The intra edge upsample process on `buf`, `num_px` samples.
fn upsample(buf: &mut [i32], num_px: usize, max: i32) {
    // At most 16 samples are upsampled.
    let mut dup = [0i32; 20];
    dup[0] = buf[OFF - 1];
    for i in -1..num_px as isize {
        dup[(i + 2) as usize] = buf[(OFF as isize + i) as usize];
    }
    dup[num_px + 2] = buf[OFF + num_px - 1];
    buf[OFF - 2] = dup[0];
    for i in 0..num_px {
        let s = -dup[i] + 9 * dup[i + 1] + 9 * dup[i + 2] - dup[i + 3];
        buf[OFF + 2 * i - 1] = round2(s, 4).clamp(0, max);
        buf[OFF + 2 * i] = dup[i + 2];
    }
}

/// The directional intra prediction process.
fn directional(
    pred: &mut [i32],
    above: &mut [i32],
    left: &mut [i32],
    b: &IntraBlock,
    w: usize,
    h: usize,
    max: i32,
) {
    let p_angle = i32::from(MODE_TO_ANGLE[usize::from(b.mode)]) + b.angle_delta * 3;
    let (mut up_above, mut up_left) = (0u32, 0u32);
    if b.edge_filter {
        if p_angle != 90 && p_angle != 180 {
            if p_angle > 90 && p_angle < 180 && w + h >= 24 {
                // The filter corner process.
                let s = left[OFF] * 5 + above[OFF - 1] * 6 + above[OFF] * 5;
                above[OFF - 1] = round2(s, 4);
                left[OFF - 1] = above[OFF - 1];
            }
            let filter_type = b.smooth_neighbour;
            // Past 180 degrees the edge above is not read, below 90 the one on the left.
            if b.have_above && p_angle < 180 {
                let strength = edge_strength(w, h, filter_type, p_angle - 90);
                let num_px = w.min(b.max_x - b.x + 1) + if p_angle < 90 { h } else { 0 } + 1;
                edge_filter(above, num_px, strength);
            }
            if b.have_left && p_angle > 90 {
                let strength = edge_strength(w, h, filter_type, p_angle - 180);
                let num_px = h.min(b.max_y - b.y + 1) + if p_angle > 180 { w } else { 0 } + 1;
                edge_filter(left, num_px, strength);
            }
        }
        let filter_type = b.smooth_neighbour;
        if use_upsample(w, h, filter_type, p_angle - 90) {
            up_above = 1;
            upsample(above, w + if p_angle < 90 { h } else { 0 }, max);
        }
        if use_upsample(w, h, filter_type, p_angle - 180) {
            up_left = 1;
            upsample(left, h + if p_angle > 180 { w } else { 0 }, max);
        }
    }
    // Interpolates `out` from the samples of `edge` at `base`, `1 << up` apart.
    let interpolate = |out: &mut [i32], edge: &[i32], base: i32, up: u32, shift: i32| {
        let edge = &edge[(OFF as i32 + base) as usize..];
        let len = out.len();
        if up == 0 {
            if shift == 0 {
                out.copy_from_slice(&edge[..len]);
            } else {
                let w0 = 32 - shift;
                for ((p, &e0), &e1) in out.iter_mut().zip(&edge[..len]).zip(&edge[1..len + 1]) {
                    *p = (e0 * w0 + e1 * shift + 16) >> 5;
                }
            }
        } else {
            let w0 = 32 - shift;
            for (p, e) in out.iter_mut().zip(edge.chunks_exact(2)) {
                *p = (e[0] * w0 + e[1] * shift + 16) >> 5;
            }
        }
    };
    if p_angle < 90 {
        let dx = i32::from(DR_INTRA_DERIVATIVE[p_angle as usize]);
        let max_base = ((w + h - 1) << up_above) as i32;
        for (i, row) in pred.chunks_exact_mut(w).enumerate() {
            let idx = (i as i32 + 1) * dx;
            let base = idx >> (6 - up_above);
            // The samples that start before maxBaseX.
            let n = (max_base - base + up_above as i32).max(0) as usize >> up_above;
            let (row, rest) = row.split_at_mut(n.min(w));
            if !row.is_empty() {
                interpolate(row, above, base, up_above, ((idx << up_above) >> 1) & 0x1F);
            }
            rest.fill(above[OFF + max_base as usize]);
        }
    } else if p_angle > 90 && p_angle < 180 {
        let dx = i32::from(DR_INTRA_DERIVATIVE[(180 - p_angle) as usize]);
        let dy = i32::from(DR_INTRA_DERIVATIVE[(p_angle - 90) as usize]);
        for (i, row) in pred.chunks_exact_mut(w).enumerate() {
            // The samples that the left edge predicts: j * 64 - (i + 1) * dx < -64.
            let from_above = (i as i32 + 1) * dx;
            let n = ((from_above - 64 + 63).max(0) >> 6) as usize;
            let (from_left, row) = row.split_at_mut(n.min(w));
            for (j, p) in from_left.iter_mut().enumerate() {
                let idx = ((i as i32) << 6) - (j as i32 + 1) * dy;
                let at = (OFF as i32 + (idx >> (6 - up_left))) as usize;
                let shift = ((idx << up_left) >> 1) & 0x1F;
                // `interpolate()` of one sample, upsampled or not.
                *p = (left[at] * (32 - shift) + left[at + 1] * shift + 16) >> 5;
            }
            if !row.is_empty() {
                let idx = ((n as i32) << 6) - from_above;
                interpolate(
                    row,
                    above,
                    idx >> (6 - up_above),
                    up_above,
                    ((idx << up_above) >> 1) & 0x1F,
                );
            }
        }
    } else if p_angle > 180 {
        let dy = i32::from(DR_INTRA_DERIVATIVE[(270 - p_angle) as usize]);
        // Where each column starts on the left edge, and its weights: row `i` reads `i` samples
        // further, `1 << up_left` apart.
        let (mut at, mut weights) = ([0usize; 64], [(0i32, 0i32); 64]);
        for j in 0..w {
            let idx = (j as i32 + 1) * dy;
            at[j] = (OFF as i32 + (idx >> (6 - up_left))) as usize;
            let shift = ((idx << up_left) >> 1) & 0x1F;
            weights[j] = (32 - shift, shift);
        }
        for (i, row) in pred.chunks_exact_mut(w).enumerate() {
            let step = i << up_left;
            for ((p, &at), &(w0, w1)) in row.iter_mut().zip(&at).zip(&weights) {
                *p = (left[at + step] * w0 + left[at + step + 1] * w1 + 16) >> 5;
            }
        }
    } else if p_angle == 90 {
        for i in 0..h {
            pred[i * w..(i + 1) * w].copy_from_slice(&above[OFF..OFF + w]);
        }
    } else {
        for i in 0..h {
            pred[i * w..(i + 1) * w].fill(left[OFF + i]);
        }
    }
}

/// The block inter prediction process (§7.11.3.4): a `w`×`h` block of `src` at `x`, `y` (in
/// 1/1024 samples, `step_x`/`step_y` apart), filtered horizontally then vertically with the
/// `Subpel_Filters` sets `filters` (`[vertical, horizontal]`, as `InterpFilters`) and rounded by
/// `rounds` (`InterRound0`, `InterRound1`). Positions are clamped to `last_x`, `last_y`.
#[allow(clippy::too_many_arguments)]
pub fn block_inter<S: Sample>(
    src: &[S],
    stride: usize,
    last_x: i32,
    last_y: i32,
    x: i32,
    y: i32,
    step_x: i32,
    step_y: i32,
    w: usize,
    h: usize,
    filters: [usize; 2],
    rounds: [u32; 2],
) -> Vec<i32> {
    let mut intermediate = Vec::new();
    let mut pred = Vec::new();
    block_inter_into(
        src,
        stride,
        last_x,
        last_y,
        x,
        y,
        step_x,
        step_y,
        w,
        h,
        filters,
        rounds,
        &mut intermediate,
        &mut pred,
    );
    pred
}

/// Like [`block_inter`], reusing `intermediate` and `pred` scratch buffers across blocks.
#[allow(clippy::too_many_arguments)]
pub fn block_inter_into<S: Sample>(
    src: &[S],
    stride: usize,
    last_x: i32,
    last_y: i32,
    x: i32,
    y: i32,
    step_x: i32,
    step_y: i32,
    w: usize,
    h: usize,
    filters: [usize; 2],
    rounds: [u32; 2],
    intermediate: &mut Vec<i32>,
    pred: &mut Vec<i32>,
) {
    // 4-tap variants for small blocks: EIGHTTAP and EIGHTTAP_SHARP use set 4, EIGHTTAP_SMOOTH 5.
    let narrow = |filter: usize, size: usize| match (filter, size <= 4) {
        (0 | 2, true) => 4,
        (1, true) => 5,
        _ => filter,
    };
    let (fh, fv) = (narrow(filters[1], w), narrow(filters[0], h));
    let round2 = |v: i32, n: u32| (v + (1 << (n - 1))) >> n;
    let inter_h = ((((h as i32 - 1) * step_y + (1 << 10) - 1) >> 10) + 8) as usize;
    let inter_len = inter_h * w;
    if intermediate.len() < inter_len {
        intermediate.resize(inter_len, 0);
    }
    let inter = &mut intermediate[..inter_len];
    for r in 0..inter_h {
        let row = ((y >> 10) + r as i32 - 3).clamp(0, last_y) as usize;
        let samples = &src[row * stride..];
        for c in 0..w {
            let p = x + step_x * c as i32;
            let taps = &SUBPEL_FILTERS[fh][((p >> 6) & 15) as usize];
            let s: i32 = (0..8)
                .map(|t| {
                    let col = ((p >> 10) + t as i32 - 3).clamp(0, last_x) as usize;
                    i32::from(taps[t]) * samples[col].to_i32()
                })
                .sum();
            inter[r * w + c] = round2(s, rounds[0]);
        }
    }
    let pred_len = w * h;
    if pred.len() < pred_len {
        pred.resize(pred_len, 0);
    }
    let out = &mut pred[..pred_len];
    for r in 0..h {
        let p = (y & 1023) + step_y * r as i32;
        let taps = &SUBPEL_FILTERS[fv][((p >> 6) & 15) as usize];
        let base = (p >> 10) as usize;
        for c in 0..w {
            let s: i32 = (0..8)
                .map(|t| i32::from(taps[t]) * inter[(base + t) * w + c])
                .sum();
            out[r * w + c] = round2(s, rounds[1]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_rect_fills_the_rows_of_the_block() {
        let mut seed = 3u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) % n
        };
        for _ in 0..2_000 {
            let w = [1, 2, 3, 4, 5, 8, 16, 32][next(8) as usize];
            let h = 1 + next(32) as usize;
            let stride = w + next(40) as usize;
            let start = next(100) as usize;
            let len = start + (h - 1) * stride + w + next(50) as usize;
            let old: Vec<u16> = (0..len).map(|_| next(1000) as u16).collect();
            let v = 1000 + next(1000) as u16;
            let mut expected = old.clone();
            for row in 0..h {
                expected[start + row * stride..][..w].fill(v);
            }
            let mut units = old;
            fill_rect(&mut units, start, stride, (w, h), v);
            assert_eq!(
                units, expected,
                "w {w}, h {h}, stride {stride}, start {start}"
            );
        }
    }

    #[test]
    fn directional_reads_only_the_edges_it_fills() {
        let mut seed = 7u32;
        let data: Vec<u8> = (0..128 * 128)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (seed >> 16) as u8
            })
            .collect();
        let sizes = [
            (2, 2),
            (2, 3),
            (3, 2),
            (3, 3),
            (2, 4),
            (4, 2),
            (4, 4),
            (4, 5),
            (5, 5),
        ];
        for mode in 1..=8 {
            for angle_delta in -3..=3 {
                for (log2w, log2h) in sizes {
                    for flags in 0..16 {
                        let b = IntraBlock {
                            x: 32,
                            y: 32,
                            log2w,
                            log2h,
                            have_left: true,
                            have_above: true,
                            have_above_right: flags & 1 != 0,
                            have_below_left: flags & 2 != 0,
                            mode,
                            angle_delta,
                            filter_intra_mode: None,
                            edge_filter: flags & 4 != 0,
                            smooth_neighbour: flags & 8 != 0,
                            max_x: 127,
                            max_y: 127,
                            bit_depth: 8,
                        };
                        // Edge samples left unfilled hold one of two values: the output must
                        // not depend on which.
                        let [a, c] = [1000, -1000].map(|unfilled| {
                            let mut scratch = Scratch::new();
                            scratch.above.fill(unfilled);
                            scratch.left.fill(unfilled);
                            let mut plane = Plane {
                                data: data.clone(),
                                stride: 128,
                                x0: 0,
                                y0: 0,
                            };
                            predict_intra(&mut plane, &b, &mut scratch);
                            plane.data
                        });
                        assert!(
                            a == c,
                            "mode {mode} delta {angle_delta} {log2w}x{log2h} {flags}"
                        );
                    }
                }
            }
        }
    }

    /// Zones 2 and 3 of the directional process against its formulas (§7.11.2.4), without the
    /// edge filter: `AboveRow` and `LeftCol` are then the samples around the block.
    #[test]
    fn directional_zones_2_and_3_match_the_spec() {
        let mut seed = 3u32;
        let data: Vec<u8> = (0..256 * 256)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (seed >> 16) as u8
            })
            .collect();
        let (x, y, stride) = (64, 64, 256);
        let at = |c: usize, r: usize| i32::from(data[r * stride + c]);
        for mode in 4..=7 {
            for angle_delta in -3..=3 {
                for log2w in 2..=6 {
                    for log2h in 2..=6 {
                        let (w, h) = (1usize << log2w, 1usize << log2h);
                        let b = IntraBlock {
                            x,
                            y,
                            log2w,
                            log2h,
                            have_left: true,
                            have_above: true,
                            have_above_right: true,
                            have_below_left: true,
                            mode,
                            angle_delta,
                            filter_intra_mode: None,
                            edge_filter: false,
                            smooth_neighbour: false,
                            max_x: 255,
                            max_y: 255,
                            bit_depth: 8,
                        };
                        let mut plane = Plane {
                            data: data.clone(),
                            stride,
                            x0: 0,
                            y0: 0,
                        };
                        predict_intra(&mut plane, &b, &mut Scratch::new());
                        // Index -1 of both is the corner; past 2 sides, the last sample again.
                        let above_row = |i: i32| match i {
                            -1 => at(x - 1, y - 1),
                            _ => at(x + (i as usize).min(2 * w - 1), y - 1),
                        };
                        let left_col = |i: i32| match i {
                            -1 => at(x - 1, y - 1),
                            _ => at(x - 1, y + (i as usize).min(2 * h - 1)),
                        };
                        let p_angle = i32::from(MODE_TO_ANGLE[usize::from(mode)]) + angle_delta * 3;
                        for i in 0..h as i32 {
                            for j in 0..w as i32 {
                                let blend = |edge: &dyn Fn(i32) -> i32, idx: i32, base: i32| {
                                    let shift = (idx >> 1) & 0x1F;
                                    round2(edge(base) * (32 - shift) + edge(base + 1) * shift, 5)
                                };
                                let expected = if p_angle > 180 {
                                    let dy =
                                        i32::from(DR_INTRA_DERIVATIVE[(270 - p_angle) as usize]);
                                    let idx = (j + 1) * dy;
                                    blend(&left_col, idx, (idx >> 6) + i)
                                } else {
                                    let dx =
                                        i32::from(DR_INTRA_DERIVATIVE[(180 - p_angle) as usize]);
                                    let dy =
                                        i32::from(DR_INTRA_DERIVATIVE[(p_angle - 90) as usize]);
                                    let idx = (j << 6) - (i + 1) * dx;
                                    if idx >> 6 >= -1 {
                                        blend(&above_row, idx, idx >> 6)
                                    } else {
                                        let idx = (i << 6) - (j + 1) * dy;
                                        blend(&left_col, idx, idx >> 6)
                                    }
                                };
                                let got = plane.at(x + j as usize, y + i as usize);
                                assert_eq!(
                                    got, expected,
                                    "mode {mode} delta {angle_delta} {w}x{h} at {i},{j}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn smooth_8bit_matches_the_wide_sums() {
        let mut seed = 1u32;
        let mut sample = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            // Often the extremes, where a sum of 16 bits could overflow.
            match seed >> 30 {
                0 => 0,
                1 | 2 => 255,
                _ => (seed >> 16 & 255) as i32,
            }
        };
        for _ in 0..200 {
            let above: [i32; 17] = std::array::from_fn(|_| sample());
            let left: [i32; 32] = std::array::from_fn(|_| sample());
            for mode in [SMOOTH_PRED, SMOOTH_V_PRED, SMOOTH_H_PRED] {
                let [narrow, wide] = [8, 10].map(|bit_depth| {
                    let b = IntraBlock {
                        x: 0,
                        y: 0,
                        log2w: 4,
                        log2h: 5,
                        have_left: true,
                        have_above: true,
                        have_above_right: false,
                        have_below_left: false,
                        mode,
                        angle_delta: 0,
                        filter_intra_mode: None,
                        edge_filter: false,
                        smooth_neighbour: false,
                        max_x: 15,
                        max_y: 31,
                        bit_depth,
                    };
                    let mut out = [0u16; 16 * 32];
                    smooth_or_paeth::<16, u16>(&mut out, 16, &above, &left, &b);
                    out
                });
                assert_eq!(narrow, wide);
            }
        }
    }
}
