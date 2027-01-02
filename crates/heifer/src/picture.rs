//! Internal YCbCr planes and YCbCr to RGB conversion (ITU-T H.273 matrix coefficients).

use std::sync::LazyLock;

use crate::DecodeControl;
use crate::{Image, Sample};

/// Crop window inside coded planar buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropWindow {
    /// Horizontal offset per plane.
    pub x: [u32; 3],
    /// Vertical offset per plane.
    pub y: [u32; 3],
    /// Cropped width per plane.
    pub widths: [u32; 3],
    /// Cropped height per plane.
    pub heights: [u32; 3],
}

impl CropWindow {
    /// A crop window covering the entire coded dimensions.
    pub const fn full(widths: [u32; 3], heights: [u32; 3]) -> Self {
        Self {
            x: [0; 3],
            y: [0; 3],
            widths,
            heights,
        }
    }
}

/// Owned planar YCbCr / monochrome picture buffers.
#[derive(Debug, Clone, Default)]
pub struct Planes<T> {
    /// Width of each plane in samples.
    pub widths: [u32; 3],
    /// Height of each plane in samples.
    pub heights: [u32; 3],
    /// Sample buffers for luma and chroma planes.
    pub planes: [Vec<T>; 3],
    /// Bit depth of luma and chroma samples.
    pub bit_depth: [u8; 2],
    /// `chroma_format_idc` (0 = mono, 1 = 4:2:0, 2 = 4:2:2, 3 = 4:4:4).
    pub chroma_format: u8,
    /// Whether samples use full range.
    pub full_range: bool,
    /// H.273 `matrix_coefficients`.
    pub matrix_coeffs: u8,
}

/// 16-bit owned planar picture (8–16 coded bits).
pub type Frame = Planes<u16>;

/// 8-bit owned planar picture.
pub type Frame8 = Planes<u8>;

impl<T> Planes<T> {
    /// Crop window covering the full coded dimensions of these planes.
    pub const fn full_window(&self) -> CropWindow {
        CropWindow::full(self.widths, self.heights)
    }
}

impl Frame {
    /// Borrows these planes without copying.
    pub(crate) fn as_view(&self) -> PictureView<'_> {
        PictureView {
            planes: SamplePlanes::U16([&self.planes[0], &self.planes[1], &self.planes[2]]),
            widths: self.widths,
            crop: self.full_window(),
            bit_depth: self.bit_depth,
            chroma_format: self.chroma_format,
            full_range: self.full_range,
            matrix_coeffs: self.matrix_coeffs,
        }
    }
}

impl Frame8 {
    /// Borrows these planes without copying.
    pub(crate) fn as_view(&self) -> PictureView<'_> {
        PictureView {
            planes: SamplePlanes::U8([&self.planes[0], &self.planes[1], &self.planes[2]]),
            widths: self.widths,
            crop: self.full_window(),
            bit_depth: self.bit_depth,
            chroma_format: self.chroma_format,
            full_range: self.full_range,
            matrix_coeffs: self.matrix_coeffs,
        }
    }
}

/// Borrowed planar samples of a decoded picture.
#[derive(Clone, Copy)]
pub(crate) enum SamplePlanes<'a> {
    U8([&'a [u8]; 3]),
    U16([&'a [u16]; 3]),
}

/// Zero-copy borrowed view of a decoded planar picture and its crop window.
#[derive(Clone, Copy)]
pub(crate) struct PictureView<'a> {
    pub(crate) planes: SamplePlanes<'a>,
    pub(crate) widths: [u32; 3],
    pub(crate) crop: CropWindow,
    pub(crate) bit_depth: [u8; 2],
    pub(crate) chroma_format: u8,
    pub(crate) full_range: bool,
    pub(crate) matrix_coeffs: u8,
}

impl PictureView<'_> {
    /// Conformance crop window of this picture.
    pub(crate) fn crop(&self) -> CropWindow {
        self.crop
    }

    /// Cropped luma width in pixels.
    pub(crate) fn width(&self) -> u32 {
        self.crop.widths[0]
    }

    /// Cropped luma height in pixels.
    pub(crate) fn height(&self) -> u32 {
        self.crop.heights[0]
    }

    /// Bit depth of luma and chroma samples.
    pub(crate) fn bit_depth(&self) -> [u8; 2] {
        self.bit_depth
    }

    /// `chroma_format_idc` (0 = monochrome, 1 = 4:2:0, 2 = 4:2:2, 3 = 4:4:4).
    pub(crate) fn chroma_format(&self) -> u8 {
        self.chroma_format
    }

    /// Whether samples use full range.
    pub(crate) fn full_range(&self) -> bool {
        self.full_range
    }

    /// H.273 `matrix_coefficients`.
    pub(crate) fn matrix_coeffs(&self) -> u8 {
        self.matrix_coeffs
    }
}

/// `(a + b + 1) / 2`, rounded down, whose sum may not fit in 32 bits.
#[inline(always)]
fn middle(a: i32, b: i32) -> i32 {
    (a | b) - ((a ^ b) >> 1)
}

/// Fractional bits of the conversion.
const FRAC: u32 = 14;

/// The R, G and B contributions of chroma along a row.
#[derive(Debug, Default)]
struct ChromaTerms {
    r: Vec<i32>,
    g: Vec<i32>,
    b: Vec<i32>,
}

impl ChromaTerms {
    fn resize(&mut self, width: usize) {
        self.r.resize(width, 0);
        self.g.resize(width, 0);
        self.b.resize(width, 0);
    }

    /// Doubles the width of `terms`: odd columns are half way between their neighbours, up to
    /// column `interpolated`; past it they repeat the last sample.
    fn widen(&mut self, terms: &Self, interpolated: usize) {
        for (out, t) in [
            (&mut self.r, &terms.r),
            (&mut self.g, &terms.g),
            (&mut self.b, &terms.b),
        ] {
            let (pairs, rest) = out.split_at_mut(interpolated);
            for ((o, &a), &b) in pairs.chunks_exact_mut(2).zip(t).zip(&t[1..]) {
                o[0] = a;
                o[1] = middle(a, b);
            }
            rest.fill(t[t.len() - 1]);
        }
    }

    /// Sets this row half way between `a` and `b`.
    fn average(&mut self, a: &Self, b: &Self) {
        for (out, a, b) in [
            (&mut self.r, &a.r, &b.r),
            (&mut self.g, &a.g, &b.g),
            (&mut self.b, &a.b, &b.b),
        ] {
            for ((o, &a), &b) in out.iter_mut().zip(a).zip(b) {
                *o = middle(a, b);
            }
        }
    }
}

/// Four times the samples of chroma along a row of pixels, less `middle`, from the rows `a` and `b`
/// that it is half way between: odd columns are too, between their neighbours, up to column
/// `interpolated`. Past it they repeat the last sample, as they do when chroma is as wide as luma.
#[inline(never)]
fn enlarge<P: Copy + Into<i32>>(
    [a, b]: [&[P]; 2],
    middle: i16,
    wide: bool,
    interpolated: usize,
    out: &mut [i16],
) {
    let sum = |a: P, b: P| a.into() as i16 + b.into() as i16;
    if !wide {
        for ((o, &a), &b) in out.iter_mut().zip(a).zip(b) {
            *o = 2 * sum(a, b) - middle;
        }
        return;
    }
    let (pairs, rest) = out.split_at_mut(interpolated);
    let (next_a, next_b) = (&a[1..], &b[1..]);
    let samples = a.iter().zip(b).zip(next_a.iter().zip(next_b));
    for (o, ((&a, &b), (&c, &d))) in pairs.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
        let first = sum(a, b) - middle / 2;
        *o = [2 * first, first + sum(c, d) - middle / 2];
    }
    if let (Some(&a), Some(&b)) = (a.last(), b.last()) {
        rest.fill(2 * sum(a, b) - middle);
    }
}

/// The factors of luma and chroma for R, G and B, with [`FRAC`] fractional bits.
#[derive(Clone, Copy)]
struct Factors {
    y: i16,
    bias: i32,
    /// Of Cr for R, of Cb and Cr for G, and of Cb for B.
    r: i16,
    g: [i16; 2],
    b: i16,
}

/// A row of pixels from luma and what [`enlarge`] gives of chroma.
#[inline(never)]
fn mix<const LARGE: bool, P: Copy + Into<i32>, S: Sample>(
    luma: &[P],
    [cb, cr]: [&[i16]; 2],
    factors: Factors,
    last: i16,
    alpha: S,
    out: &mut [S],
) {
    let mut done = 0;
    if SSE2 {
        let blocks = (out.as_chunks_mut().0.iter_mut()).zip(luma.as_chunks().0);
        let chroma = cb.as_chunks().0.iter().zip(cr.as_chunks().0);
        for ((out, luma), (cb, cr)) in blocks.zip(chroma) {
            mix_block::<LARGE, P, S>(luma, [cb, cr], factors, last, alpha, out);
        }
        done = luma.len() / BLOCK * BLOCK;
    }
    let (luma, cb, cr) = (&luma[done..], &cb[done..], &cr[done..]);
    let out = &mut out[4 * done..];
    let times = |factor: i16, v: i16| i32::from(factor) * i32::from(v);
    let to_out = |v: i32| {
        let v = (v >> FRAC).clamp(-32768, 32767) as i16;
        S::from_u16(v.min(last) as u16 ^ (1 << 15))
    };
    let pixels = out.as_chunks_mut::<4>().0.iter_mut();
    for (((px, &y), &cb), &cr) in pixels.zip(luma).zip(cb).zip(cr) {
        let y = times(factors.y, y.into() as i16) + factors.bias;
        let g = times(factors.g[0], cb) + times(factors.g[1], cr);
        let more = if LARGE { i32::from(cb) << 16 } else { 0 };
        *px = [
            to_out(y + (times(factors.r, cr) >> 2)),
            to_out(y + (g >> 2)),
            to_out(y + ((times(factors.b, cb) + more) >> 2)),
            alpha,
        ];
    }
}

/// [`mix`] when luma is added as it is.
#[inline(never)]
fn mix_full<P: Copy + Into<i32>, S: Sample>(
    luma: &[P],
    [cb, cr]: [&[i16]; 2],
    factors: Factors,
    max: i16,
    alpha: S,
    out: &mut [S],
) {
    let times = |factor: i16, v: i16| i32::from(factor) * i32::from(v);
    let pixels = out.as_chunks_mut::<4>().0.iter_mut();
    for (((px, &y), &cb), &cr) in pixels.zip(luma).zip(cb).zip(cr) {
        let y = y.into() as i16;
        let add = |term: i32| {
            let v = y.wrapping_add(((term + (1 << (FRAC + 1))) >> (FRAC + 2)) as i16);
            S::from_u16(v.clamp(0, max) as u16)
        };
        let g = times(factors.g[0], cb) + times(factors.g[1], cr);
        *px = [
            add(times(factors.r, cr)),
            add(g),
            add(times(factors.b, cb)),
            alpha,
        ];
    }
}

/// x86-64 without AVX2.
const SSE2: bool = cfg!(all(target_arch = "x86_64", not(target_feature = "avx2")));

/// Pixels converted at once.
const BLOCK: usize = 32;

/// [`mix`] for a block of pixels, each step in a loop apart: LLVM makes vectors of these for SSE2,
/// and none of the plain loop.
#[inline(never)]
fn mix_block<const LARGE: bool, P: Copy + Into<i32>, S: Sample>(
    luma: &[P; BLOCK],
    [cb, cr]: [&[i16; BLOCK]; 2],
    factors: Factors,
    last: i16,
    alpha: S,
    out: &mut [S; 4 * BLOCK],
) {
    let times = |factor: i16, v: i16| i32::from(factor) * i32::from(v);
    let mut y = [0i32; BLOCK];
    for (y, &v) in y.iter_mut().zip(luma) {
        *y = times(factors.y, v.into() as i16) + factors.bias;
    }
    let mut rgb = [[0u16; BLOCK]; 3];
    channel(&y, |i| times(factors.r, cr[i]) >> 2, last, &mut rgb[0]);
    let g = |i: usize| (times(factors.g[0], cb[i]) + times(factors.g[1], cr[i])) >> 2;
    channel(&y, g, last, &mut rgb[1]);
    let more = |i: usize| if LARGE { i32::from(cb[i]) << 16 } else { 0 };
    let b = |i: usize| (times(factors.b, cb[i]) + more(i)) >> 2;
    channel(&y, b, last, &mut rgb[2]);
    let [r, g, b] = &rgb;
    if size_of::<S>() == 1 {
        // Pixels of 32 bits, that vectors hold: LLVM writes bytes one at a time.
        let mut pixels = [0u32; BLOCK];
        for (i, px) in pixels.iter_mut().enumerate() {
            let [rg, ba] = [r[i] | g[i] << 8, b[i] | alpha.to_u16() << 8];
            *px = u32::from(rg) | u32::from(ba) << 16;
        }
        for (px, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(pixels) {
            *px = v.to_le_bytes().map(|v| S::from_u16(v.into()));
        }
        return;
    }
    for (i, px) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *px = [
            S::from_u16(r[i]),
            S::from_u16(g[i]),
            S::from_u16(b[i]),
            alpha,
        ];
    }
}

/// Narrowed by groups of 8, for LLVM to fill whole vectors: halves cost a stall when read back.
#[inline(always)]
fn channel(y: &[i32; BLOCK], term: impl Fn(usize) -> i32, last: i16, out: &mut [u16; BLOCK]) {
    let mut sums = [0i32; BLOCK];
    for i in 0..BLOCK {
        sums[i] = (y[i] + term(i)) >> FRAC;
    }
    let groups = out.as_chunks_mut::<8>().0.iter_mut();
    for (out, sums) in groups.zip(sums.as_chunks::<8>().0) {
        for (out, sum) in out.iter_mut().zip(sums) {
            *out = (*sum).clamp(-32768, 32767) as u16;
        }
    }
    for out in out {
        *out = (*out as i16).min(last) as u16 ^ (1 << 15);
    }
}

/// A transfer function and its inverse, from tables: six powers a pixel took a minute on the
/// largest images. Within 0.2 of a 16-bit step of the exact values, and 1.1 for the first 8.
struct Curves {
    linear: Box<[f64]>,
    coded: Box<[f64]>,
}

impl Curves {
    /// Even steps of the coded values, from 0 to 1.
    const STEPS: u32 = 1 << 14;
    /// 2^-48 as the bits of an `f32`, below which light counts as black. From there on, every
    /// power of two has 128 steps: the curves are steep near black.
    const BLACK: u32 = (127 - 48) << 23;
    const SHIFT: u32 = 23 - 7;

    fn new(linear: fn(f64) -> f64, coded: fn(f64) -> f64) -> Self {
        let light = |i: u32| f64::from(f32::from_bits(Self::BLACK + (i << Self::SHIFT)));
        // One more step than there are, to interpolate the last value with.
        Self {
            linear: (0..=Self::STEPS + 1)
                .map(|i| linear((f64::from(i) / f64::from(Self::STEPS)).min(1.0)))
                .collect(),
            coded: (0..=48 * 128 + 1)
                .map(|i| coded(light(i).min(1.0)))
                .collect(),
        }
    }

    fn linear(&self, coded: f64) -> f64 {
        let at = coded.clamp(0.0, 1.0) * f64::from(Self::STEPS);
        let i = at as usize;
        self.linear[i] + (self.linear[i + 1] - self.linear[i]) * (at - i as f64)
    }

    fn coded(&self, linear: f64) -> f64 {
        let bits = (linear.clamp(0.0, 1.0) as f32).to_bits();
        let bits = bits.saturating_sub(Self::BLACK);
        let i = (bits >> Self::SHIFT) as usize;
        let part = f64::from(bits % (1 << Self::SHIFT)) / f64::from(1 << Self::SHIFT);
        self.coded[i] + (self.coded[i + 1] - self.coded[i]) * part
    }
}

/// SMPTE ST 2084, with 1 for 10000 cd/m².
static PQ: LazyLock<Curves> = LazyLock::new(|| {
    const M1: f64 = 0.159_301_757_812_5;
    const M2: f64 = 78.843_75;
    const C1: f64 = 0.835_937_5;
    const C2: f64 = 18.851_562_5;
    const C3: f64 = 18.687_5;
    let linear = |coded: f64| {
        let n = coded.powf(1.0 / M2);
        ((n - C1).max(0.0) / (C2 - C3 * n)).powf(1.0 / M1)
    };
    let coded = |linear: f64| {
        let n = linear.powf(M1);
        ((C1 + C2 * n) / (1.0 + C3 * n)).powf(M2)
    };
    Curves::new(linear, coded)
});

/// The OETF of Rec. ITU-R BT.2100 for HLG.
static HLG: LazyLock<Curves> = LazyLock::new(|| {
    const A: f64 = 0.178_832_77;
    const B: f64 = 0.284_668_92;
    const C: f64 = 0.559_910_73;
    let linear = |coded: f64| {
        if coded <= 0.5 {
            coded * coded / 3.0
        } else {
            (((coded - C) / A).exp() + B) / 12.0
        }
    };
    let coded = |linear: f64| {
        if linear <= 1.0 / 12.0 {
            (3.0 * linear).sqrt()
        } else {
            A * (12.0 * linear - B).ln() + C
        }
    };
    Curves::new(linear, coded)
});

/// Decoded planes in their native sample width: `u8` for 8 bits, where the decoder gives them so.
pub(crate) enum NativeFrame {
    // Only the video decoders give them.
    #[cfg_attr(not(feature = "avif"), allow(dead_code))]
    U8(Frame8),
    #[cfg_attr(not(any(feature = "heic", feature = "avif")), allow(dead_code))]
    U16(Frame),
    /// Lent by the HEVC decoder.
    #[cfg(feature = "heic")]
    Hevc(crate::heif::hevc::SequencePicture),
}

impl NativeFrame {
    pub(crate) fn as_view(&self) -> PictureView<'_> {
        match self {
            Self::U8(f) => f.as_view(),
            Self::U16(f) => f.as_view(),
            #[cfg(feature = "heic")]
            Self::Hevc(picture) => picture.view(),
        }
    }

    /// Some lines of it around the row `row`, or all: the row that they start with, and the one after
    /// the last that can be converted from them.
    #[cfg_attr(not(feature = "heic"), allow(unused_variables))] // Only HEVC lends some lines.
    pub(crate) fn view_at(&self, row: u32) -> (PictureView<'_>, u32, u32) {
        match self {
            #[cfg(feature = "heic")]
            Self::Hevc(picture) => picture.view_at(row),
            Self::U8(_) | Self::U16(_) => {
                let view = self.as_view();
                (view, 0, view.height())
            }
        }
    }

    /// The number of pixels that it holds, those cropped included.
    pub(crate) fn pixels(&self) -> u64 {
        let (width, height) = match self {
            Self::U8(f) => (f.widths[0], f.heights[0]),
            Self::U16(f) => (f.widths[0], f.heights[0]),
            #[cfg(feature = "heic")]
            Self::Hevc(picture) => picture.coded_size(),
        };
        u64::from(width) * u64::from(height)
    }

    /// Like [`frame_view_to_rgba_sized`].
    pub(crate) fn to_rgba_sized<S: Sample>(
        &self,
        params: ColorParams,
        width: u32,
        height: u32,
        threads: usize,
    ) -> Image<S> {
        let view = |row| self.view_at(row);
        lines_to_rgba(&view, params, None, width, height, threads, None, false)
    }
}

/// Reusable per-thread row buffers for [`frame_to_rgba_into_with_scratch`].
#[derive(Debug, Default)]
pub(crate) struct ColorScratch {
    above: ChromaTerms,
    below: ChromaTerms,
    blended: ChromaTerms,
    wide: ChromaTerms,
    chroma: [Vec<i16>; 2],
}

/// How to interpret YCbCr samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorParams {
    /// `matrix_coefficients` (H.273): 0 = identity (GBR), 1 = BT.709, 5/6 = BT.601, 8 = YCgCo,
    /// 9 = BT.2020, 11 = YDzDx, 14 = ICtCp, 15 = IPT-C2, 16/17 = YCgCo-Re/Ro.
    pub matrix: u16,
    /// Whether samples use the full range (otherwise "video" range, e.g. 16..235 for 8-bit).
    pub full_range: bool,
}

impl ColorParams {
    /// Colour description of an HEVC stream's VUI. When absent, HEVC specifies limited range,
    /// and the matrix is unspecified (treated as BT.601).
    pub fn from_frame(frame: &Frame) -> Self {
        Self {
            matrix: u16::from(frame.matrix_coeffs),
            full_range: frame.full_range,
        }
    }

    /// Colour description of a decoded frame view's VUI.
    pub(crate) fn from_view(view: &PictureView<'_>) -> Self {
        Self {
            matrix: u16::from(view.matrix_coeffs()),
            full_range: view.full_range(),
        }
    }
}

/// `(Kr, Kb)` for a matrix coefficients code point.
fn kr_kb(matrix: u16) -> (f64, f64) {
    match matrix {
        1 => (0.2126, 0.0722),
        4 => (0.30, 0.11),
        7 => (0.212, 0.087),
        9 | 10 => (0.2627, 0.0593),
        12 => (0.2290, 0.0793), // derived from Display P3 primaries
        _ => (0.299, 0.114),    // 5, 6 and unspecified: BT.601
    }
}

/// Converts a decoded frame to an RGBA image (alpha opaque). Subsampled chroma is upsampled
/// bilinearly, with the chroma samples on the even luma rows and columns, as Apple's decoder
/// does: decoded photos then match what Apple's devices show.
pub fn frame_to_rgba(frame: &Frame, params: ColorParams) -> Image {
    frame_to_rgba_as(frame, params)
}

/// Like [`frame_to_rgba`], for an image of `S` samples: `u8` halves the memory at 8 bits.
pub fn frame_to_rgba_as<S: Sample>(frame: &Frame, params: ColorParams) -> Image<S> {
    frame_to_rgba_sized(frame, params, frame.widths[0], frame.heights[0])
}

/// Like [`frame_to_rgba`], for the top-left `width`×`height` pixels of `frame` (clamped to its
/// size): what is coded past them is padding and leaves no trace in the image.
pub fn frame_to_rgba_sized<S: Sample>(
    frame: &Frame,
    params: ColorParams,
    width: u32,
    height: u32,
) -> Image<S> {
    let view = frame.as_view();
    frame_view_to_rgba_sized(&view, params, width, height, 1)
}

/// Like [`frame_to_rgba`], but writes the top-left `width`×`height` pixels of `frame` (clamped
/// to its size) into the rows `out` (4 samples per pixel, each row at least `width` pixels), so
/// that grid tiles can be converted in place in the final image.
pub fn frame_to_rgba_into<S: Sample>(
    frame: &Frame,
    params: ColorParams,
    out: &mut [&mut [S]],
    width: usize,
    height: usize,
) {
    let mut scratch = ColorScratch::default();
    frame_to_rgba_into_with_scratch(frame, params, out, width, height, &mut scratch);
}

/// Like [`frame_to_rgba_into`], reusing `scratch` row buffers across tiles of a grid.
pub(crate) fn frame_to_rgba_into_with_scratch<S: Sample>(
    frame: &Frame,
    params: ColorParams,
    out: &mut [&mut [S]],
    width: usize,
    height: usize,
    scratch: &mut ColorScratch,
) {
    let view = frame.as_view();
    frame_view_to_rgba_into_with_scratch(&view, params, None, out, width, height, scratch, false);
}

/// Effective RGB bit depth decoded from a coded frame with `matrix_coefficients`.
///
/// For YCgCo-Re (16) and YCgCo-Ro (17), ITU-T H.273 Table 4 specifies that the coded Y/Cg/Co
/// bit depth is 2 or 1 bits deeper than the reconstructed RGB bit depth.
pub(crate) fn effective_rgb_depth(coded_depth: u8, matrix: u16) -> u8 {
    match matrix {
        16 => coded_depth.saturating_sub(2).max(1),
        17 => coded_depth.saturating_sub(1).max(1),
        _ => coded_depth,
    }
}

pub(crate) fn frame_view_to_rgba_sized<S: Sample>(
    view: &PictureView<'_>,
    params: ColorParams,
    width: u32,
    height: u32,
    threads: usize,
) -> Image<S> {
    frame_view_to_rgba_sized_with_transfer(view, params, None, width, height, threads, None, false)
}

/// Converts rows of an image of `w × h` pixels, the first ones, into `out`, which holds as many as
/// are to be. Leaves those that are not converted yet once `control` is cancelled.
#[allow(clippy::too_many_arguments)]
pub(crate) fn view_to_rgba_bands<S: Sample>(
    view: &PictureView<'_>,
    params: ColorParams,
    transfer: Option<u16>,
    out: &mut [S],
    size: (usize, usize),
    threads: usize,
    control: Option<&DecodeControl>,
    monochrome_range: bool,
) {
    let view = |_| (*view, 0, view.height());
    lines_to_rgba_bands(
        &view,
        params,
        transfer,
        out,
        size,
        threads,
        control,
        monochrome_range,
    );
}

/// Like [`view_to_rgba_bands`], from lines that are not in one piece: see [`NativeFrame::view_at`].
#[allow(clippy::too_many_arguments)]
fn lines_to_rgba_bands<'v, S: Sample>(
    view_at: &(impl Fn(u32) -> (PictureView<'v>, u32, u32) + Sync),
    params: ColorParams,
    transfer: Option<u16>,
    out: &mut [S],
    (w, h): (usize, usize),
    threads: usize,
    control: Option<&DecodeControl>,
    monochrome_range: bool,
) {
    let stride = (w * 4).max(1);
    // One band of rows per thread, for images large enough to be worth starting threads.
    let threads = threads.clamp(1, (out.len() >> 20).max(1));
    let band = (out.len() / stride).div_ceil(threads).max(1);
    let convert = |i: usize, mut rows: &mut [S]| {
        let mut scratch = ColorScratch::default();
        let mut row = i * band;
        while row < h && rows.len() >= stride {
            let (view, first, end) = view_at(row as u32);
            let (first, end) = (first as usize, end as usize);
            let count = (rows.len() / stride).min(end - row);
            let (now, later) = rows.split_at_mut(count * stride);
            view_to_rgba_rows(
                &view,
                params,
                transfer,
                now.chunks_exact_mut(stride)
                    .take_while(|_| !control.is_some_and(DecodeControl::is_cancelled)),
                row - first,
                w,
                h - first,
                &mut scratch,
                monochrome_range,
            );
            (rows, row) = (later, row + count);
        }
    };
    let mut bands = out.chunks_mut(band * stride).enumerate();
    let first = bands.next();
    std::thread::scope(|s| {
        for (i, rows) in bands {
            s.spawn(move || convert(i, rows));
        }
        if let Some((i, rows)) = first {
            convert(i, rows);
        }
    });
}

/// Leaves the rows that are not converted yet once `control` is cancelled.
#[allow(clippy::too_many_arguments)]
pub(crate) fn frame_view_to_rgba_sized_with_transfer<S: Sample>(
    view: &PictureView<'_>,
    params: ColorParams,
    transfer: Option<u16>,
    width: u32,
    height: u32,
    threads: usize,
    control: Option<&DecodeControl>,
    monochrome_range: bool,
) -> Image<S> {
    let view = |_| (*view, 0, view.height());
    lines_to_rgba(
        &view,
        params,
        transfer,
        width,
        height,
        threads,
        control,
        monochrome_range,
    )
}

/// Like [`frame_view_to_rgba_sized_with_transfer`], from lines that are not in one piece: see
/// [`NativeFrame::view_at`].
#[allow(clippy::too_many_arguments)]
fn lines_to_rgba<'v, S: Sample>(
    view_at: &(impl Fn(u32) -> (PictureView<'v>, u32, u32) + Sync),
    params: ColorParams,
    transfer: Option<u16>,
    width: u32,
    height: u32,
    threads: usize,
    control: Option<&DecodeControl>,
    monochrome_range: bool,
) -> Image<S> {
    let (view, ..) = view_at(0);
    let (w, h) = (width.min(view.width()), height.min(view.height()));
    let mut data = vec![S::default(); w as usize * h as usize * 4];
    lines_to_rgba_bands(
        view_at,
        params,
        transfer,
        &mut data,
        (w as usize, h as usize),
        threads,
        control,
        monochrome_range,
    );
    let bd = view.bit_depth();
    Image::new(
        w,
        h,
        S::depth(effective_rgb_depth(bd[0].max(bd[1]), params.matrix)),
        false,
        data,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn frame_view_to_rgba_into_with_scratch<S: Sample>(
    view: &PictureView<'_>,
    params: ColorParams,
    transfer: Option<u16>,
    out: &mut [&mut [S]],
    width: usize,
    height: usize,
    scratch: &mut ColorScratch,
    monochrome_range: bool,
) {
    view_to_rgba_rows(
        view,
        params,
        transfer,
        out.iter_mut().map(|row| &mut **row),
        0,
        width,
        height,
        scratch,
        monochrome_range,
    );
}

/// Converts the rows of the image from `first_row` on into `out_rows`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn view_to_rgba_rows<'o, S: Sample + 'o>(
    view: &PictureView<'_>,
    params: ColorParams,
    transfer: Option<u16>,
    mut out_rows: impl Iterator<Item = &'o mut [S]>,
    first_row: usize,
    width: usize,
    height: usize,
    scratch: &mut ColorScratch,
    monochrome_range: bool,
) {
    // One copy of the conversion for every caller: it is called once per row.
    let out_rows: &mut dyn Iterator<Item = &'o mut [S]> = &mut out_rows;
    match view.planes {
        SamplePlanes::U8(planes) => planes_to_rgba_into_with_scratch(
            planes,
            view.widths.map(|v| v as usize),
            view.crop,
            view.bit_depth,
            params,
            transfer,
            out_rows,
            first_row,
            width,
            height,
            scratch,
            monochrome_range,
        ),
        SamplePlanes::U16(planes) => planes_to_rgba_into_with_scratch(
            planes,
            view.widths.map(|v| v as usize),
            view.crop,
            view.bit_depth,
            params,
            transfer,
            out_rows,
            first_row,
            width,
            height,
            scratch,
            monochrome_range,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn planes_to_rgba_into_with_scratch<'o, P: Copy + Into<i32>, S: Sample + 'o>(
    planes: [&[P]; 3],
    strides: [usize; 3],
    crop: CropWindow,
    bit_depth: [u8; 2],
    params: ColorParams,
    transfer: Option<u16>,
    out_rows: &mut dyn Iterator<Item = &'o mut [S]>,
    first_row: usize,
    width: usize,
    height: usize,
    scratch: &mut ColorScratch,
    monochrome_range: bool,
) {
    let (w, h) = (crop.widths[0] as usize, crop.heights[0] as usize);
    let (width, height) = (width.min(w), height.min(h));
    if width == 0 || height == 0 {
        return;
    }
    let bd_y = bit_depth[0];
    let bd_c = bit_depth[1];
    let out_depth = S::depth(effective_rgb_depth(bd_y.max(bd_c), params.matrix));
    let max_out = f64::from((1u32 << out_depth) - 1);
    let alpha = S::from_u16(((1u32 << out_depth) - 1) as u16);
    let rows = (first_row..height).zip(out_rows);
    let (lx0, ly0) = (crop.x[0] as usize, crop.y[0] as usize);
    let luma_stride = strides[0];
    let luma_row = |y: usize| {
        let start = (ly0 + y) * luma_stride + lx0;
        &planes[0][start..start + width]
    };

    // 1.0 at 8 bits: `unci` images can have fewer.
    let unit = |depth: u8| 2f64.powi(i32::from(depth) - 8);
    // Black and the white-black range of luma, or of G, B and R.
    let (y_off, y_scale) = if params.full_range {
        (0.0, f64::from((1u32 << bd_y) - 1))
    } else {
        (16.0 * unit(bd_y), 219.0 * unit(bd_y))
    };
    let to_out_f = |v: f64| {
        let v = (v - y_off) * max_out / y_scale;
        S::from_u16(v.round().clamp(0.0, max_out) as u16)
    };

    if crop.widths[1] == 0 || crop.heights[1] == 0 {
        if monochrome_range {
            // Alpha planes honour their own signal range across every container layout.
            for (y, out_row) in rows {
                for (px, &v) in out_row[..width * 4].chunks_exact_mut(4).zip(luma_row(y)) {
                    let g = to_out_f(f64::from(v.into()));
                    px.copy_from_slice(&[g, g, g, alpha]);
                }
            }
        } else {
            // Standalone monochrome: the range flag is ignored, as macOS, libheif and ffmpeg do.
            let scale = max_out / f64::from((1u32 << bd_y) - 1);
            for (y, out_row) in rows {
                for (px, &v) in out_row[..width * 4].chunks_exact_mut(4).zip(luma_row(y)) {
                    let g = S::from_u16((f64::from(v.into()) * scale).round() as u16);
                    px.copy_from_slice(&[g, g, g, alpha]);
                }
            }
        }
        return;
    }

    let (cw, chh) = (crop.widths[1], crop.heights[1]);
    // Rounded up: an odd luma size has (size + 1) / 2 subsampled chroma samples.
    let (sx, sy) = (
        crop.widths[0].div_ceil(cw.max(1)),
        crop.heights[0].div_ceil(chh.max(1)),
    );
    let (kr, kb) = kr_kb(params.matrix);
    let kg = 1.0 - kr - kb;

    // Normalizes chroma to -0.5..0.5.
    let c_scale = if params.full_range {
        f64::from((1u32 << bd_c) - 1)
    } else {
        224.0 * unit(bd_c)
    };
    let c_mid = f64::from(1u32 << (bd_c - 1));
    let cwu = cw as usize;
    let (cb_x0, cb_y0) = (crop.x[1] as usize, crop.y[1] as usize);
    let (cr_x0, cr_y0) = (crop.x[2] as usize, crop.y[2] as usize);
    let (cb_stride, cr_stride) = (strides[1], strides[2]);

    if matches!(params.matrix, 16 | 17) {
        // YCgCo-Re (16) and YCgCo-Ro (17): exact reversible lifting inverse (ITU-T H.273 Table 4).
        // Coded Y/Cg/Co depth is RGB depth + 2 (Re) or + 1 (Ro).
        let rgb_depth = effective_rgb_depth(bd_y.max(bd_c), params.matrix);
        let max_rgb = (1i32 << rgb_depth) - 1;
        let c_mid_i = 1i32 << (bd_c - 1);
        let max_out_i = (1i32 << out_depth) - 1;
        let xcs: Vec<usize> = (0..width as u32)
            .map(|x| (x / sx).min(cw - 1) as usize)
            .collect();
        let scale = |v: i32| {
            let v = v.clamp(0, max_rgb);
            let s = if out_depth == rgb_depth {
                v
            } else if out_depth < rgb_depth {
                v >> (rgb_depth - out_depth)
            } else {
                (v * max_out_i + max_rgb / 2) / max_rgb
            };
            S::from_u16(s as u16)
        };
        for (y, out_row) in rows {
            let yc = (y as u32 / sy).min(chh - 1) as usize;
            let cb_start = (cb_y0 + yc) * cb_stride + cb_x0;
            let cr_start = (cr_y0 + yc) * cr_stride + cr_x0;
            let cb_row = &planes[1][cb_start..cb_start + cwu];
            let cr_row = &planes[2][cr_start..cr_start + cwu];
            for ((px, &yv), &xc) in out_row[..width * 4]
                .chunks_exact_mut(4)
                .zip(luma_row(y))
                .zip(&xcs)
            {
                let cg = cb_row[xc].into() - c_mid_i;
                let co = cr_row[xc].into() - c_mid_i;
                let tmp = yv.into() - (cg >> 1);
                let g = tmp + cg;
                let b = tmp - (co >> 1);
                let r = b + co;
                px.copy_from_slice(&[scale(r), scale(g), scale(b), alpha]);
            }
        }
        return;
    }

    if params.matrix == 11 {
        // SMPTE ST 2085 (YDzDx, ITU-T H.273 Table 4):
        // Forward: Y' = E'_G, D'_z = (0.986566 * E'_B - E'_G) / 2, D'_x = (E'_R - 0.991902 * E'_G) / 2.
        let xcs: Vec<usize> = (0..width as u32)
            .map(|x| (x / sx).min(cw - 1) as usize)
            .collect();
        let to_s = |v: f64| S::from_u16((v * max_out).round().clamp(0.0, max_out) as u16);
        for (y, out_row) in rows {
            let yc = (y as u32 / sy).min(chh - 1) as usize;
            let cb_start = (cb_y0 + yc) * cb_stride + cb_x0;
            let cr_start = (cr_y0 + yc) * cr_stride + cr_x0;
            let cb_row = &planes[1][cb_start..cb_start + cwu];
            let cr_row = &planes[2][cr_start..cr_start + cwu];
            for ((px, &yv), &xc) in out_row[..width * 4]
                .chunks_exact_mut(4)
                .zip(luma_row(y))
                .zip(&xcs)
            {
                let yp = (f64::from(yv.into()) - y_off) / y_scale;
                let dz = (f64::from(cb_row[xc].into()) - c_mid) / c_scale;
                let dx = (f64::from(cr_row[xc].into()) - c_mid) / c_scale;
                let e_r = 0.991_902 * yp + 2.0 * dx;
                let e_g = yp;
                let e_b = (yp + 2.0 * dz) / 0.986_566;
                px.copy_from_slice(&[to_s(e_r), to_s(e_g), to_s(e_b), alpha]);
            }
        }
        return;
    }

    if matches!(params.matrix, 14 | 15) {
        // ICtCp (14, Rec. ITU-R BT.2100 Table 7: PQ and HLG) and IPT-C2 (15).
        // Note: matrix 15 remains refused in `check_matrix` because Dolby Vision Profile 5
        // requires proprietary RPU reshaping metadata not carried in `nclx`.
        let xcs: Vec<usize> = (0..width as u32)
            .map(|x| (x / sx).min(cw - 1) as usize)
            .collect();
        let is_hlg = params.matrix == 14 && transfer == Some(18);
        let curves = if is_hlg { &*HLG } else { &*PQ };
        for (y, out_row) in rows {
            let yc = (y as u32 / sy).min(chh - 1) as usize;
            let cb_start = (cb_y0 + yc) * cb_stride + cb_x0;
            let cr_start = (cr_y0 + yc) * cr_stride + cr_x0;
            let cb_row = &planes[1][cb_start..cb_start + cwu];
            let cr_row = &planes[2][cr_start..cr_start + cwu];
            for ((px, &yv), &xc) in out_row[..width * 4]
                .chunks_exact_mut(4)
                .zip(luma_row(y))
                .zip(&xcs)
            {
                let i = (f64::from(yv.into()) - y_off) / y_scale;
                let c1 = (f64::from(cb_row[xc].into()) - c_mid) / c_scale;
                let c2 = (f64::from(cr_row[xc].into()) - c_mid) / c_scale;
                let (lp, mp, sp) = if params.matrix == 14 {
                    if is_hlg {
                        // Inverse of BT.2100 Table 7 HLG M2:
                        // [[2048, 2048, 0], [3625, -7465, 3840], [9500, -9212, -288]] / 4096.
                        (
                            i + 0.015_718_580 * c1 + 0.209_581_068 * c2,
                            i - 0.015_718_580 * c1 - 0.209_581_068 * c2,
                            i + 1.021_271_080 * c1 - 0.605_274_491 * c2,
                        )
                    } else {
                        // Inverse of BT.2100 Table 7 PQ M2:
                        // [[2048, 2048, 0], [6610, -13613, 7003], [17933, -17390, -543]] / 4096.
                        (
                            i + 0.008_609_037 * c1 + 0.111_029_625 * c2,
                            i - 0.008_609_037 * c1 - 0.111_029_625 * c2,
                            i + 0.560_031_336 * c1 - 0.320_627_175 * c2,
                        )
                    }
                } else {
                    (
                        i + 0.097_569 * c1 + 0.205_226 * c2,
                        i - 0.113_876 * c1 + 0.133_217 * c2,
                        i + 0.032_615 * c1 - 0.676_887 * c2,
                    )
                };
                let [l, m, s] = [lp, mp, sp].map(|v| curves.linear(v));
                let r = 3.436_606_694 * l - 2.506_452_118 * m + 0.069_845_424 * s;
                let g = -0.791_329_555 * l + 1.983_600_451 * m - 0.192_270_896 * s;
                let b = -0.025_949_899 * l - 0.098_913_714 * m + 1.124_863_613 * s;
                let to_s = |v: f64| {
                    S::from_u16((curves.coded(v) * max_out).round().clamp(0.0, max_out) as u16)
                };
                px.copy_from_slice(&[to_s(r), to_s(g), to_s(b), alpha]);
            }
        }
        return;
    }

    // The identity matrix needs whole planes (H.265, E.3.1): with subsampled chroma, it stands for
    // "unspecified".
    if params.matrix != 0 || (sx, sy) != (1, 1) {
        // Fixed point with FRAC fractional bits. Every step is a plain loop over a row, with the
        // chroma terms kept apart per channel: that is what the compiler vectorizes.
        const HALF: i32 = 1 << (FRAC - 1);
        let scale = max_out * f64::from(1u32 << FRAC);
        let fixed = |v: f64| (v * scale).round() as i32;
        let y_base = y_off as i32;
        let y_mul = fixed(1.0 / y_scale);
        // 2^15 less than the pixel, which then saturates in `i16`: one instruction for both bounds.
        let y_bias = HALF - y_mul * y_base - (1 << (FRAC + 15));
        // Full range at the output depth: luma is added as it is, in 16-bit lanes.
        let same_scale = y_base == 0 && y_mul == 1 << FRAC && out_depth <= 12;
        let c_base = c_mid as i32;
        // The terms of 1-bit chroma, of uncompressed images, could go over 32 bits with a luma of 16.
        // The pixels are the same past this, the smallest or the largest.
        const LARGEST: i32 = 1_400_000_000;
        let term = |v: f64| fixed(v).min(LARGEST / c_base);
        let (r_mul, b_mul, gr_mul, gb_mul) = (
            term(2.0 * (1.0 - kr) / c_scale),
            term(2.0 * (1.0 - kb) / c_scale),
            term(kr * 2.0 * (1.0 - kr) / kg / c_scale),
            term(kb * 2.0 * (1.0 - kb) / kg / c_scale),
        );
        let c_mul = fixed(1.0 / c_scale);
        let max = (1i32 << out_depth) - 1;
        let last = (max - (1 << 15)) as i16;
        let to_out = |v: i32| {
            let v = (v >> FRAC).clamp(-32768, 32767) as i16;
            S::from_u16(v.min(last) as u16 ^ (1 << 15))
        };
        let last_row = (height.saturating_sub(1) / sy as usize).min(chh as usize - 1);
        let last_column = (width.saturating_sub(1) / sx as usize).min(cwu - 1);
        let chroma_cols = last_column + 1;
        let pair_count = last_column.min(width / 2);
        let done = pair_count * 2;
        // Chroma terms (R, G, B contributions) of one chroma row. The conversion is linear, so
        // interpolating the terms is interpolating the chroma samples.
        let row_terms = |yc: usize, t: &mut ChromaTerms| {
            let cb_start = (cb_y0 + yc) * cb_stride + cb_x0;
            let cr_start = (cr_y0 + yc) * cr_stride + cr_x0;
            let cb_row = &planes[1][cb_start..cb_start + chroma_cols];
            let cr_row = &planes[2][cr_start..cr_start + chroma_cols];
            if params.matrix == 8 {
                // YCgCo: G = Y + Cg, R = Y - Cg + Co, B = Y - Cg - Co.
                let terms = t.r.iter_mut().zip(&mut t.g).zip(&mut t.b);
                for (((r, g), b), (&cg, &co)) in terms.zip(cb_row.iter().zip(cr_row)) {
                    let (cg, co) = (cg.into() - c_base, co.into() - c_base);
                    let term = |v: i32| c_mul.saturating_mul(v).clamp(-LARGEST, LARGEST);
                    (*r, *g, *b) = (term(co - cg), term(-cg), term(-cg - co));
                }
                return;
            }
            for (r, &cr) in t.r.iter_mut().zip(cr_row) {
                *r = r_mul * (cr.into() - c_base);
            }
            for (b, &cb) in t.b.iter_mut().zip(cb_row) {
                *b = b_mul * (cb.into() - c_base);
            }
            for ((g, &cb), &cr) in t.g.iter_mut().zip(cb_row).zip(cr_row) {
                *g = gr_mul * (cr.into() - c_base) + gb_mul * (cb.into() - c_base);
            }
        };
        let small = |v: i32| i16::try_from(v).ok();
        // Chroma is enlarged in 16 bits when four samples and all factors fit in them.
        if params.matrix != 8
            && sx <= 2
            && (8..=12).contains(&bd_c)
            && bd_y < 16
            && b_mul < 1 << 16
            && let (Some(y), Some(r), Some(gb), Some(gr)) =
                (small(y_mul), small(r_mul), small(gb_mul), small(gr_mul))
        {
            let factors = Factors {
                y,
                bias: y_bias,
                r,
                g: [-gb, -gr],
                b: b_mul as i16,
            };
            for chroma in &mut scratch.chroma {
                chroma.resize(width, 0);
            }
            for (y, out_row) in rows {
                // Chroma rows sit on even luma rows (4:2:0); odd rows are in between.
                let above = (y / sy as usize).min(chh as usize - 1);
                let below = if sy == 2 && y % 2 == 1 {
                    (above + 1).min(last_row)
                } else {
                    above
                };
                let starts = [(1, cb_x0, cb_y0, cb_stride), (2, cr_x0, cr_y0, cr_stride)];
                for (out, (c, x0, y0, stride)) in scratch.chroma.iter_mut().zip(starts) {
                    let rows = [above, below]
                        .map(|yc| &planes[c][(y0 + yc) * stride + x0..][..chroma_cols]);
                    enlarge(rows, (4 * c_base) as i16, sx == 2, done, &mut out[..width]);
                }
                let chroma = scratch.chroma.each_ref().map(|chroma| &chroma[..width]);
                let (luma, out) = (luma_row(y), &mut out_row[..width * 4]);
                if same_scale && !SSE2 {
                    mix_full(luma, chroma, factors, max as i16, alpha, out);
                } else if b_mul < 1 << 15 {
                    mix::<false, P, S>(luma, chroma, factors, last, alpha, out);
                } else {
                    mix::<true, P, S>(luma, chroma, factors, last, alpha, out);
                }
            }
            return;
        }
        // Terms of the chroma rows above and below the current luma row.
        scratch.above.resize(chroma_cols);
        scratch.below.resize(chroma_cols);
        scratch.blended.resize(chroma_cols);
        if sx == 2 {
            scratch.wide.resize(width);
        }
        let (mut above, mut below, blended, wide) = (
            &mut scratch.above,
            &mut scratch.below,
            &mut scratch.blended,
            &mut scratch.wide,
        );
        let mut loaded = (usize::MAX, usize::MAX);
        for (y, out_row) in rows {
            // Vertically: chroma rows sit on even luma rows (4:2:0); odd rows are in between.
            let j = y / sy as usize;
            let next = if sy == 2 && y % 2 == 1 {
                (j + 1).min(last_row)
            } else {
                j
            };
            if loaded.0 != j {
                if loaded.1 == j {
                    std::mem::swap(&mut above, &mut below);
                } else {
                    row_terms(j.min(chh as usize - 1), above);
                }
                loaded = (j, usize::MAX);
            }
            if next != j && loaded.1 != next {
                row_terms(next, below);
                loaded.1 = next;
            }
            let terms = if next == j {
                &*above
            } else {
                blended.average(above, below);
                &*blended
            };
            let tr_s = &terms.r;
            let tg_s = &terms.g;
            let tb_s = &terms.b;
            let luma = luma_row(y);
            if sx <= 2 {
                // Widening the terms first leaves one plain loop per pixel, which vectorizes.
                let wide = if sx == 2 {
                    wide.widen(terms, done);
                    &*wide
                } else {
                    terms
                };
                let row = &mut out_row[..width * 4];
                let columns = (row.chunks_exact_mut(4).zip(luma))
                    .zip(&wide.r)
                    .zip(&wide.g)
                    .zip(&wide.b);
                if same_scale {
                    for ((((px, &yv), &r), &g), &b) in columns {
                        // The luma term has no fractional bits: only the chroma ones are rounded.
                        let yv = yv.into() as i16;
                        let add = |t: i32| {
                            let v = yv.wrapping_add(((t + HALF) >> FRAC) as i16);
                            S::from_u16(v.clamp(0, max as i16) as u16)
                        };
                        px[0] = add(r);
                        px[1] = add(-g);
                        px[2] = add(b);
                        px[3] = alpha;
                    }
                    continue;
                }
                for ((((px, &yv), &r), &g), &b) in columns {
                    let yf = y_mul * yv.into() + y_bias;
                    px[0] = to_out(yf + r);
                    px[1] = to_out(yf - g);
                    px[2] = to_out(yf + b);
                    px[3] = alpha;
                }
            } else {
                // 4:1:1, for `unci` images.
                let pixels = out_row[..width * 4].chunks_exact_mut(4).zip(luma);
                for (x, (px, &yv)) in pixels.enumerate() {
                    let xc = (x / sx as usize).min(last_column);
                    let yf = y_mul * yv.into() + y_bias;
                    px[0] = to_out(yf + tr_s[xc]);
                    px[1] = to_out(yf - tg_s[xc]);
                    px[2] = to_out(yf + tb_s[xc]);
                    px[3] = alpha;
                }
            }
        }
        return;
    }

    // Identity matrix: planes are G, B, R.
    let xcs: Vec<usize> = (0..width as u32)
        .map(|x| (x / sx).min(cw - 1) as usize)
        .collect();
    let chroma_rows = |y: usize| {
        let yc = (y as u32 / sy).min(chh - 1) as usize;
        let cb_start = (cb_y0 + yc) * cb_stride + cb_x0;
        let cr_start = (cr_y0 + yc) * cr_stride + cr_x0;
        (
            yc,
            &planes[1][cb_start..cb_start + cwu],
            &planes[2][cr_start..cr_start + cwu],
        )
    };
    for (y, out_row) in rows {
        let (_, cb_row, cr_row) = chroma_rows(y);
        let pixels = out_row[..width * 4]
            .chunks_exact_mut(4)
            .zip(luma_row(y))
            .zip(&xcs);
        for ((px, &g), &xc) in pixels {
            let (b, r) = (f64::from(cb_row[xc].into()), f64::from(cr_row[xc].into()));
            px.copy_from_slice(&[
                to_out_f(r),
                to_out_f(f64::from(g.into())),
                to_out_f(b),
                alpha,
            ]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The forms of [`mix`] differ in speed only.
    #[test]
    fn forms_of_mix_agree() {
        fn agree<S: Sample + std::fmt::Debug>(depth: u8) {
            let max = (1i32 << depth) - 1;
            let mut seed = 1u32;
            let mut next = |n: i32| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 8) as i32 % n
            };
            for _ in 0..500 {
                let luma: [u16; BLOCK] = std::array::from_fn(|_| next(max + 1) as u16);
                let chroma: [[i16; BLOCK]; 2] =
                    std::array::from_fn(|_| std::array::from_fn(|_| (next(16384) - 8192) as i16));
                let factors = Factors {
                    y: 1 << FRAC,
                    bias: (1 << (FRAC - 1)) - (1 << (FRAC + 15)),
                    r: next(32768) as i16,
                    g: [-next(16384) as i16, -next(16384) as i16],
                    b: next(32768) as i16,
                };
                let (alpha, last) = (S::from_u16(max as u16), (max - (1 << 15)) as i16);
                let row = || [S::default(); 4 * BLOCK];
                let [cb, cr] = &chroma;
                let (mut plain, mut block, mut full) = (row(), row(), row());
                for i in 0..BLOCK {
                    let (c, out) = ([&cb[i..=i], &cr[i..=i]], &mut plain[4 * i..][..4]);
                    mix::<false, _, _>(&luma[i..=i], c, factors, last, alpha, out);
                }
                mix_block::<false, _, _>(&luma, [cb, cr], factors, last, alpha, &mut block);
                mix_full(&luma, [cb, cr], factors, max as i16, alpha, &mut full);
                assert_eq!(plain, block);
                assert_eq!(plain, full);

                for i in 0..BLOCK {
                    let (c, out) = ([&cb[i..=i], &cr[i..=i]], &mut plain[4 * i..][..4]);
                    mix::<true, _, _>(&luma[i..=i], c, factors, last, alpha, out);
                }
                mix_block::<true, _, _>(&luma, [cb, cr], factors, last, alpha, &mut block);
                assert_eq!(plain, block);
            }
        }
        agree::<u8>(8);
        agree::<u16>(8);
        agree::<u16>(12);
    }

    /// Large enough to be converted in bands, one per thread, with an odd number of rows.
    #[test]
    fn bands_match_one_thread() {
        let (w, h) = (1024u32, 1027u32);
        let frame = Frame {
            widths: [w, w / 2, w / 2],
            heights: [h, h.div_ceil(2), h.div_ceil(2)],
            planes: [w * h, w / 2 * h.div_ceil(2), w / 2 * h.div_ceil(2)]
                .map(|n| (0..n).map(|i| (i * 37 + i / 911) as u16 & 255).collect()),
            bit_depth: [8, 8],
            chroma_format: 1,
            full_range: true,
            matrix_coeffs: 1,
        };
        let params = ColorParams {
            matrix: 1,
            full_range: true,
        };
        let view = frame.as_view();
        let one = frame_view_to_rgba_sized::<u8>(&view, params, w, h, 1);
        for threads in [2, 3, 4] {
            assert_eq!(
                frame_view_to_rgba_sized::<u8>(&view, params, w, h, threads),
                one
            );
        }
    }

    /// Every chroma pair, against the 14-bit fixed-point formula the fast paths must equal.
    #[test]
    fn full_range_is_exact() {
        for depth in [8u8, 12] {
            let max = (1i32 << depth) - 1;
            let sample = |i: i32| (i * max / 255) as u16;
            let luma = |i: i32| sample((i * 7 + i / 256 * 31) & 255);
            let frame = Frame {
                widths: [256; 3],
                heights: [256; 3],
                planes: [
                    (0..1 << 16).map(luma).collect(),
                    (0..1 << 16).map(|i| sample(i & 255)).collect(),
                    (0..1 << 16).map(|i| sample(i >> 8)).collect(),
                ],
                bit_depth: [depth; 2],
                chroma_format: 3,
                full_range: true,
                matrix_coeffs: 6,
            };
            let image: Image = frame_to_rgba(&frame, ColorParams::from_frame(&frame));
            for (i, px) in (0..).zip(image.data.chunks_exact(4)) {
                let mid = (max + 1) / 2;
                let (cb, cr) = (
                    i32::from(sample(i & 255)) - mid,
                    i32::from(sample(i >> 8)) - mid,
                );
                // 1.402, 0.714136, 0.344136 and 1.772, times 2^14.
                let terms = [22970 * cr, -(11700 * cr + 5638 * cb), 29032 * cb];
                let y = i32::from(luma(i)) << 14;
                let rgb = terms.map(|t| ((y + (1 << 13) + t) >> 14).clamp(0, max) as u16);
                assert_eq!(px, [rgb[0], rgb[1], rgb[2], max as u16], "{depth} {i}");
            }
        }
    }

    /// The farthest chroma from grey, whose terms are the largest sums.
    #[test]
    fn extreme_colours_fit_in_32_bits() {
        for (depth, full_range, matrix) in [([16, 16], false, 9), ([16, 16], true, 9)]
            .into_iter()
            .chain([([16, 8], false, 9), ([16, 2], true, 9), ([16, 1], true, 9)])
            .chain([([16, 16], false, 8), ([16, 1], true, 8), ([1, 16], true, 9)])
        {
            let [luma, chroma] = depth.map(|depth: u8| ((1u32 << depth) - 1) as u16);
            for i in 0..8 {
                let pick = |bit: i32, max| if i >> bit & 1 == 0 { 0 } else { max };
                let (y, cb, cr) = (pick(0, luma), pick(1, chroma), pick(2, chroma));
                let frame = Frame {
                    widths: [4, 2, 2],
                    heights: [4, 2, 2],
                    planes: [vec![y; 16], vec![cb; 4], vec![cr; 4]],
                    bit_depth: depth,
                    chroma_format: 1,
                    full_range,
                    matrix_coeffs: matrix,
                };
                let params = ColorParams::from_frame(&frame);
                let unit = |depth: u8| 2f64.powi(i32::from(depth) - 8);
                let [ranges, mids] = [1.0, 0.5].map(|half| {
                    depth
                        .map(|depth| half * 2f64.powi(i32::from(depth)))
                        .map(f64::floor)
                });
                let (y, c_scale) = if full_range {
                    (f64::from(y) / (ranges[0] - 1.0), ranges[1] - 1.0)
                } else {
                    let black = 16.0 * unit(depth[0]);
                    (
                        (f64::from(y) - black) / (219.0 * unit(depth[0])),
                        224.0 * unit(depth[1]),
                    )
                };
                let [cb, cr] = [cb, cr].map(|c| (f64::from(c) - mids[1]) / c_scale);
                let rgb = if matrix == 8 {
                    [y - cb + cr, y + cb, y - cb - cr]
                } else {
                    let (kr, kb) = kr_kb(u16::from(matrix));
                    let (r, b) = (y + 2.0 * (1.0 - kr) * cr, y + 2.0 * (1.0 - kb) * cb);
                    [r, (y - kr * r - kb * b) / (1.0 - kr - kb), b]
                };
                let image: Image = frame_to_rgba(&frame, params);
                let max = f64::from((1u32 << image.bit_depth) - 1);
                for px in image.data.chunks_exact(4) {
                    for (&found, v) in px.iter().zip(rgb) {
                        let expected = (v * max).clamp(0.0, max);
                        let apart = (f64::from(found) - expected).abs();
                        assert!(apart <= 3.0, "{depth:?} {i}: {found}, not {expected}");
                    }
                }
            }
        }
    }

    fn frame(y: u16, cb: u16, cr: u16) -> Frame {
        Frame {
            widths: [2, 1, 1],
            heights: [2, 1, 1],
            planes: [vec![y; 4], vec![cb], vec![cr]],
            bit_depth: [8, 8],
            chroma_format: 1,
            full_range: false,
            matrix_coeffs: 2,
        }
    }

    #[test]
    fn chroma_past_the_picture_is_not_interpolated_into_it() {
        let padded = Frame {
            widths: [4, 2, 2],
            heights: [4, 2, 2],
            planes: [vec![128; 16], vec![128, 0, 0, 0], vec![128, 255, 255, 255]],
            bit_depth: [8, 8],
            chroma_format: 1,
            full_range: true,
            matrix_coeffs: 6,
        };
        let params = ColorParams::from_frame(&padded);
        let image: Image<u8> = frame_to_rgba_sized(&padded, params, 2, 2);
        assert_eq!(image.data, [128, 128, 128, 255].repeat(4));
    }

    #[test]
    fn odd_sizes_keep_chroma_subsampled() {
        // 3×3 4:2:0 (2×2 chroma, as AV1 codes odd sizes): the right column and bottom row use
        // the last chroma sample, not the samples of the next pixels.
        let odd = Frame {
            widths: [3, 2, 2],
            heights: [3, 2, 2],
            planes: [vec![128; 9], vec![128; 4], vec![128, 128, 128, 255]],
            bit_depth: [8, 8],
            chroma_format: 1,
            full_range: true,
            matrix_coeffs: 6,
        };
        let image: Image<u8> = frame_to_rgba_as(&odd, ColorParams::from_frame(&odd));
        let red: Vec<u8> = image.data.chunks_exact(4).map(|px| px[0]).collect();
        // Cr rises only in the bottom-right chroma sample; odd rows and columns interpolate.
        assert_eq!(red, [128, 128, 128, 128, 173, 217, 128, 217, 255]);
    }

    #[test]
    fn grey_and_primaries() {
        let full = ColorParams {
            matrix: 6,
            full_range: true,
        };
        let img: Image = frame_to_rgba(&frame(128, 128, 128), full);
        assert_eq!(&img.data[..4], &[128, 128, 128, 255]);
        // Limited range black and white.
        let limited = ColorParams {
            matrix: 1,
            full_range: false,
        };
        assert_eq!(
            &frame_to_rgba(&frame(16, 128, 128), limited).data[..3],
            &[0, 0, 0]
        );
        assert_eq!(
            &frame_to_rgba(&frame(235, 128, 128), limited).data[..3],
            &[255, 255, 255]
        );
        // Pure red in BT.601 full range: Y=76, Cb=85, Cr=255.
        let red: Image = frame_to_rgba(&frame(76, 85, 255), full);
        assert!(
            red.data[0] >= 253 && red.data[1] <= 2 && red.data[2] <= 2,
            "{:?}",
            &red.data[..3]
        );
    }

    #[test]
    fn cropped_view_u8_and_u16_match_cropped_frame() {
        fn crop_frame(frame: &Frame8, crop: CropWindow) -> Frame {
            let mut planes = [Vec::new(), Vec::new(), Vec::new()];
            for p in 0..3 {
                let stride = frame.widths[p] as usize;
                for y in 0..crop.heights[p] as usize {
                    let start = (crop.y[p] as usize + y) * stride + crop.x[p] as usize;
                    planes[p].extend(
                        frame.planes[p][start..start + crop.widths[p] as usize]
                            .iter()
                            .copied()
                            .map(u16::from),
                    );
                }
            }
            Frame {
                widths: crop.widths,
                heights: crop.heights,
                planes,
                bit_depth: frame.bit_depth,
                chroma_format: frame.chroma_format,
                full_range: frame.full_range,
                matrix_coeffs: frame.matrix_coeffs,
            }
        }

        fn make_frames(
            coded_w: u32,
            coded_h: u32,
            crop: CropWindow,
            chroma_format: u8,
            full_range: bool,
            matrix_coeffs: u8,
        ) -> (Frame, Frame8, Frame) {
            let (sw, sh) = match chroma_format {
                0 => (1, 1),
                1 => (2, 2),
                2 => (2, 1),
                _ => (1, 1),
            };
            let (cw, ch) = if chroma_format == 0 {
                (0, 0)
            } else {
                (coded_w / sw, coded_h / sh)
            };
            let widths = [coded_w, cw, cw];
            let heights = [coded_h, ch, ch];
            let fill = |c: usize, len: usize| -> Vec<u8> {
                (0..len)
                    .map(|i| ((i * 37 + c * 91 + 17) & 0xFF) as u8)
                    .collect()
            };
            let planes8 = [
                fill(0, (widths[0] * heights[0]) as usize),
                fill(1, (widths[1] * heights[1]) as usize),
                fill(2, (widths[2] * heights[2]) as usize),
            ];
            let frame8 = Frame8 {
                widths,
                heights,
                planes: planes8.clone(),
                bit_depth: [8, 8],
                chroma_format,
                full_range,
                matrix_coeffs,
            };
            let frame16 = Frame {
                widths,
                heights,
                planes: planes8.map(|p| p.into_iter().map(u16::from).collect()),
                bit_depth: [8, 8],
                chroma_format,
                full_range,
                matrix_coeffs,
            };
            let cropped = crop_frame(&frame8, crop);
            (frame16, frame8, cropped)
        }

        let cases = [
            // 4:2:0 with non-zero crop window and odd clipped width/height.
            (
                16,
                16,
                CropWindow {
                    x: [4, 2, 2],
                    y: [2, 1, 1],
                    widths: [10, 5, 5],
                    heights: [12, 6, 6],
                },
                1u8,
                false,
                1u8,
                9u32,
                11u32,
            ),
            // 4:4:4 with crop window and full matrix 0 (identity GBR).
            (
                10,
                10,
                CropWindow {
                    x: [2, 2, 2],
                    y: [3, 3, 3],
                    widths: [7, 7, 7],
                    heights: [6, 6, 6],
                },
                3u8,
                true,
                0u8,
                6u32,
                5u32,
            ),
            // 4:4:4 with BT.709.
            (
                12,
                8,
                CropWindow {
                    x: [3, 3, 3],
                    y: [1, 1, 1],
                    widths: [8, 8, 8],
                    heights: [7, 7, 7],
                },
                3u8,
                true,
                1u8,
                7u32,
                7u32,
            ),
            // Monochrome with crop window.
            (
                12,
                10,
                CropWindow {
                    x: [4, 0, 0],
                    y: [2, 0, 0],
                    widths: [7, 0, 0],
                    heights: [7, 0, 0],
                },
                0u8,
                false,
                2u8,
                5u32,
                6u32,
            ),
        ];

        for (cw, ch, crop, fmt, full_range, matrix, out_w, out_h) in cases {
            let (f16, f8, cropped) = make_frames(cw, ch, crop, fmt, full_range, matrix);
            let params = ColorParams {
                matrix: u16::from(matrix),
                full_range,
            };

            let expected_u8: Image<u8> = frame_to_rgba_sized(&cropped, params, out_w, out_h);
            let v8 = PictureView {
                planes: SamplePlanes::U8([&f8.planes[0], &f8.planes[1], &f8.planes[2]]),
                widths: f8.widths,
                crop,
                bit_depth: f8.bit_depth,
                chroma_format: f8.chroma_format,
                full_range: f8.full_range,
                matrix_coeffs: f8.matrix_coeffs,
            };
            let v16 = PictureView {
                planes: SamplePlanes::U16([&f16.planes[0], &f16.planes[1], &f16.planes[2]]),
                widths: f16.widths,
                crop,
                bit_depth: f16.bit_depth,
                chroma_format: f16.chroma_format,
                full_range: f16.full_range,
                matrix_coeffs: f16.matrix_coeffs,
            };
            assert_eq!(
                frame_view_to_rgba_sized::<u8>(&v8, params, out_w, out_h, 3),
                expected_u8
            );
            assert_eq!(
                frame_view_to_rgba_sized::<u8>(&v16, params, out_w, out_h, 3),
                expected_u8
            );

            let expected_u16: Image<u16> = frame_to_rgba_sized(&cropped, params, out_w, out_h);
            assert_eq!(
                frame_view_to_rgba_sized::<u16>(&v8, params, out_w, out_h, 3),
                expected_u16
            );
            assert_eq!(
                frame_view_to_rgba_sized::<u16>(&v16, params, out_w, out_h, 3),
                expected_u16
            );

            // Strided offset into a larger canvas also matches bit-for-bit.
            let canvas_w = out_w as usize + 5;
            let canvas_h = out_h as usize + 4;
            let stride = canvas_w * 4;
            let mut canvas = vec![0u8; stride * canvas_h];
            let mut scratch = ColorScratch::default();
            let rows = canvas.chunks_exact_mut(stride).skip(2);
            view_to_rgba_rows(
                &v8,
                params,
                None,
                rows.map(|row| &mut row[3 * 4..]),
                0,
                out_w as usize,
                out_h as usize,
                &mut scratch,
                false,
            );
            for y in 0..out_h as usize {
                let actual_row =
                    &canvas[(2 + y) * stride + 3 * 4..(2 + y) * stride + (3 + out_w as usize) * 4];
                let expected_row =
                    &expected_u8.data[y * out_w as usize * 4..(y + 1) * out_w as usize * 4];
                assert_eq!(actual_row, expected_row);
            }
        }
    }

    /// Found by review: GBR ignored the limited range, and YCgCo was decoded as BT.601.
    #[test]
    fn gbr_in_limited_range_and_ycgco() {
        let pixel = |[y, cb, cr]: [u16; 3], matrix, full_range| -> Vec<u16> {
            let frame = Frame {
                widths: [1; 3],
                heights: [1; 3],
                planes: [vec![y], vec![cb], vec![cr]],
                bit_depth: [8, 8],
                chroma_format: 3,
                full_range,
                matrix_coeffs: matrix as u8,
            };
            let image: Image = frame_to_rgba(&frame, ColorParams { matrix, full_range });
            image.data[..3].to_vec()
        };
        assert_eq!(pixel([16, 235, 126], 0, false), [128, 0, 255]);
        assert_eq!(pixel([1, 2, 3], 0, true), [3, 1, 2]);
        // Y = (R + 2G + B) / 4, Cg = (2G - R - B) / 4, Co = (R - B) / 2, from 128.
        assert_eq!(pixel([100, 78, 178], 8, true), [200, 50, 100]);
    }

    #[test]
    fn curve_tables_are_close_to_the_exact_curves() {
        let pq = |linear: f64| {
            let n = linear.powf(2610.0 / 16384.0);
            ((3424.0 + 2413.0 * 32.0 * n) / (4096.0 + 2392.0 * 32.0 * n)).powf(2523.0 / 32.0)
        };
        for i in 0..=1_000_003u32 {
            let v = f64::from(i) / 1_000_003.0;
            // Both ways, light as small as 2^-60 included.
            let light = 2f64.powf(-60.0 * v);
            assert!(
                (PQ.coded(light) - pq(light)).abs() * 65535.0 < 0.2,
                "{light}"
            );
            let most = if v * 65536.0 < 8.0 { 1.1 } else { 0.2 };
            assert!((pq(PQ.linear(v)) - v).abs() * 65535.0 < most, "{v}");
            assert!((HLG.coded(HLG.linear(v)) - v).abs() * 65535.0 < most, "{v}");
        }
    }

    #[test]
    fn rare_h273_matrices_match_reference_formulas() {
        // 1. YCgCo-Re (16) and YCgCo-Ro (17): exact reversible lifting round-trip (ITU-T H.273 Table 4).
        let rgb_samples: &[[i32; 3]] = &[
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [17, 128, 254],
            [200, 50, 100],
            [1, 2, 3],
        ];
        for (matrix, rgb_depth, extra) in [(16u16, 8u8, 2u8), (16, 10, 2), (17, 8, 1), (17, 7, 1)] {
            let coded_depth = rgb_depth + extra;
            let c_mid = 1i32 << (coded_depth - 1);
            let n = rgb_samples.len() as u32;
            let mut y_plane = Vec::new();
            let mut cg_plane = Vec::new();
            let mut co_plane = Vec::new();
            let mut expected_rgb = Vec::new();
            for &[r8, g8, b8] in rgb_samples {
                let (r, g, b) = if rgb_depth >= 8 {
                    let s = rgb_depth - 8;
                    (r8 << s, g8 << s, b8 << s)
                } else {
                    let s = 8 - rgb_depth;
                    (r8 >> s, g8 >> s, b8 >> s)
                };
                let co = r - b;
                let t = b + (co >> 1);
                let cg = g - t;
                let y = t + (cg >> 1);
                y_plane.push(y as u16);
                cg_plane.push((cg + c_mid) as u16);
                co_plane.push((co + c_mid) as u16);
                expected_rgb.push([r as u16, g as u16, b as u16]);
            }
            let frame = Frame {
                widths: [n; 3],
                heights: [1; 3],
                planes: [y_plane, cg_plane, co_plane],
                bit_depth: [coded_depth; 2],
                chroma_format: 3,
                full_range: true,
                matrix_coeffs: matrix as u8,
            };
            let decoded: Image<u16> = frame_to_rgba(&frame, ColorParams::from_frame(&frame));
            assert_eq!(decoded.bit_depth, rgb_depth, "matrix {matrix}");
            for (px, exp) in decoded.data.chunks_exact(4).zip(&expected_rgb) {
                assert_eq!(&px[..3], exp, "matrix {matrix} depth {rgb_depth}");
            }
        }

        // 2. YDzDx (11, SMPTE ST 2085 / ITU-T H.273 Table 4):
        // Forward: Y' = E'_G, D'_z = (0.986566 * E'_B - E'_G) / 2, D'_x = (E'_R - 0.991902 * E'_G) / 2.
        for full_range in [true, false] {
            let max = 1023.0f64;
            let (y_off, y_scale, c_mid, c_scale) = if full_range {
                (0.0, 1023.0, 512.0, 1023.0)
            } else {
                (64.0, 876.0, 512.0, 896.0)
            };
            let test_rgb: &[[f64; 3]] = &[[0.5, 0.5, 0.5], [0.8, 0.4, 0.2], [0.2, 0.7, 0.9]];
            let mut y_p = Vec::new();
            let mut dz_p = Vec::new();
            let mut dx_p = Vec::new();
            for &[r, g, b] in test_rgb {
                let yp = g;
                let dz = (0.986_566 * b - g) / 2.0;
                let dx = (r - 0.991_902 * g) / 2.0;
                y_p.push((yp * y_scale + y_off).round() as u16);
                dz_p.push((dz * c_scale + c_mid).round() as u16);
                dx_p.push((dx * c_scale + c_mid).round() as u16);
            }
            let frame = Frame {
                widths: [test_rgb.len() as u32; 3],
                heights: [1; 3],
                planes: [y_p, dz_p, dx_p],
                bit_depth: [10, 10],
                chroma_format: 3,
                full_range,
                matrix_coeffs: 11,
            };
            let decoded: Image<u16> = frame_to_rgba(&frame, ColorParams::from_frame(&frame));
            for (px, &[r, g, b]) in decoded.data.chunks_exact(4).zip(test_rgb) {
                for (c, &exp) in [r, g, b].iter().enumerate() {
                    let exp_q = (exp * max).round() as i32;
                    assert!(
                        (i32::from(px[c]) - exp_q).abs() <= 3,
                        "YDzDx full={full_range} ch {c}: {} vs {exp_q}",
                        px[c]
                    );
                }
            }
        }

        // 3. ICtCp (14, Rec. ITU-R BT.2100 Table 7) for both PQ (transfer 16) and HLG (transfer 18).
        let pq_oetf = |l: f64| -> f64 {
            const M1: f64 = 0.159_301_757_812_5;
            const M2: f64 = 78.843_75;
            const C1: f64 = 0.835_937_5;
            const C2: f64 = 18.851_562_5;
            const C3: f64 = 18.687_5;
            let lm = l.clamp(0.0, 1.0).powf(M1);
            ((C1 + C2 * lm) / (1.0 + C3 * lm)).powf(M2)
        };
        let pq_eotf = |v: f64| -> f64 {
            const M1: f64 = 0.159_301_757_812_5;
            const M2: f64 = 78.843_75;
            const C1: f64 = 0.835_937_5;
            const C2: f64 = 18.851_562_5;
            const C3: f64 = 18.687_5;
            let n = v.clamp(0.0, 1.0).powf(1.0 / M2);
            ((n - C1).max(0.0) / (C2 - C3 * n)).powf(1.0 / M1)
        };
        let hlg_oetf = |e: f64| -> f64 {
            const A: f64 = 0.178_832_77;
            const B: f64 = 0.284_668_92;
            const C: f64 = 0.559_910_73;
            let e = e.clamp(0.0, 1.0);
            if e <= 1.0 / 12.0 {
                (3.0 * e).sqrt()
            } else {
                A * (12.0 * e - B).ln() + C
            }
        };
        let hlg_inv_oetf = |v: f64| -> f64 {
            const A: f64 = 0.178_832_77;
            const B: f64 = 0.284_668_92;
            const C: f64 = 0.559_910_73;
            let v = v.clamp(0.0, 1.0);
            if v <= 0.5 {
                v * v / 3.0
            } else {
                (((v - C) / A).exp() + B) / 12.0
            }
        };
        let test_rgb: &[[f64; 3]] = &[[0.5, 0.5, 0.5], [0.7, 0.3, 0.2], [0.1, 0.6, 0.8]];
        for (transfer, is_hlg) in [(16u16, false), (18u16, true)] {
            let mut i_p = Vec::new();
            let mut ct_p = Vec::new();
            let mut cp_p = Vec::new();
            for &[rp, gp, bp] in test_rgb {
                let (r, g, b) = if is_hlg {
                    (hlg_inv_oetf(rp), hlg_inv_oetf(gp), hlg_inv_oetf(bp))
                } else {
                    (pq_eotf(rp), pq_eotf(gp), pq_eotf(bp))
                };
                // BT.2100 Table 7 M1: RGB -> LMS.
                let l = (1688.0 * r + 2146.0 * g + 262.0 * b) / 4096.0;
                let m = (683.0 * r + 2951.0 * g + 462.0 * b) / 4096.0;
                let s = (99.0 * r + 309.0 * g + 3688.0 * b) / 4096.0;
                let (lp, mp, sp) = if is_hlg {
                    (hlg_oetf(l), hlg_oetf(m), hlg_oetf(s))
                } else {
                    (pq_oetf(l), pq_oetf(m), pq_oetf(s))
                };
                let (ii, ct, cp) = if is_hlg {
                    (
                        0.5 * lp + 0.5 * mp,
                        (3625.0 * lp - 7465.0 * mp + 3840.0 * sp) / 4096.0,
                        (9500.0 * lp - 9212.0 * mp - 288.0 * sp) / 4096.0,
                    )
                } else {
                    (
                        0.5 * lp + 0.5 * mp,
                        (6610.0 * lp - 13613.0 * mp + 7003.0 * sp) / 4096.0,
                        (17933.0 * lp - 17390.0 * mp - 543.0 * sp) / 4096.0,
                    )
                };
                i_p.push((ii * 1023.0).round() as u16);
                ct_p.push((ct * 1023.0 + 512.0).round() as u16);
                cp_p.push((cp * 1023.0 + 512.0).round() as u16);
            }
            let frame = Frame {
                widths: [test_rgb.len() as u32; 3],
                heights: [1; 3],
                planes: [i_p, ct_p, cp_p],
                bit_depth: [10, 10],
                chroma_format: 3,
                full_range: true,
                matrix_coeffs: 14,
            };
            let view = frame.as_view();
            let decoded: Image<u16> = frame_view_to_rgba_sized_with_transfer(
                &view,
                ColorParams::from_frame(&frame),
                Some(transfer),
                test_rgb.len() as u32,
                1,
                1,
                None,
                false,
            );
            for (px, &[r, g, b]) in decoded.data.chunks_exact(4).zip(test_rgb) {
                for (c, &exp) in [r, g, b].iter().enumerate() {
                    let exp_q = (exp * 1023.0).round() as i32;
                    assert!(
                        (i32::from(px[c]) - exp_q).abs() <= 4,
                        "ICtCp transfer={transfer} ch {c}: {} vs {exp_q}",
                        px[c]
                    );
                }
            }
        }
    }
}
