//! Picture reconstruction: intra prediction (§8.4.4.2), scaling and inverse transforms
//! (§8.6), and adding the residual. In-loop filters (deblocking, SAO) are applied afterwards.

use std::ops::{Add, Mul, Shr, Sub};
use std::panic::AssertUnwindSafe;

use crate::ahead::{AllBands, Publisher, RowsPicture};
use crate::decoder::picture_threads;
use crate::filters::{
    self, CODED, EdgeMotion, Edges, FilterContext, FilterInfo, INTER, SliceFilterParams,
};
use crate::inter;
use crate::inter16;
use crate::pairs::{self, Residual};
use crate::params::{Pps, ScalingList, Sps};
use crate::scan::{CtbLayout, is_before};
use crate::syntax::{
    CodingUnit, PaletteSamples, PredictionUnit, SaoParams, Scaling, Sink, TransformBlock,
    each_unit, fill_units, next_mark, reset_grid, rows_in, units_down_to,
};
use crate::{Cancel, Error};

/// A signed number, of which the compiler puts several in a vector.
pub(crate) trait Lane:
    Copy
    + Ord
    + From<i16>
    + Add<Output = Self>
    + Sub<Output = Self>
    + Mul<Output = Self>
    + Shr<u8, Output = Self>
{
    /// A sample, which fits.
    fn of(v: i32) -> Self;
    fn int(self) -> i32;
}

impl Lane for i16 {
    #[inline(always)]
    fn of(v: i32) -> Self {
        v as Self
    }

    #[inline(always)]
    fn int(self) -> i32 {
        self.into()
    }
}

impl Lane for i32 {
    #[inline(always)]
    fn of(v: i32) -> Self {
        v
    }

    #[inline(always)]
    fn int(self) -> i32 {
        self
    }
}

/// A number for intra prediction: `u16` holds every sum up to 10 bits per sample, twice as many
/// in a vector, `i32` those of any picture.
trait Sum: Copy + Default {
    fn new(v: i32) -> Self;
    fn int(self) -> i32;
    fn plus(self, v: Self) -> Self;
    fn minus(self, v: Self) -> Self;
    fn times(self, v: Self) -> Self;
    fn shift(self, n: u32) -> Self;
    /// The sample of this prediction and of a residual, of at most `max`.
    fn add_residual<T: PlaneSample>(self, residual: i32, max: i32) -> T;
}

macro_rules! sum {
    ($t:ty, |$v:ident, $residual:ident, $max:ident| $sample:expr) => {
        impl Sum for $t {
            #[inline(always)]
            fn new(v: i32) -> Self {
                v as Self
            }
            #[inline(always)]
            fn int(self) -> i32 {
                self.into()
            }
            #[inline(always)]
            fn plus(self, v: Self) -> Self {
                self.wrapping_add(v)
            }
            #[inline(always)]
            fn minus(self, v: Self) -> Self {
                self.wrapping_sub(v)
            }
            #[inline(always)]
            fn times(self, v: Self) -> Self {
                self.wrapping_mul(v)
            }
            #[inline(always)]
            fn shift(self, n: u32) -> Self {
                self >> n
            }
            #[inline(always)]
            fn add_residual<T: PlaneSample>(self, $residual: i32, $max: i32) -> T {
                let $v = self;
                $sample
            }
        }
    };
}
sum!(u16, |v, residual, max| T::from_sum(v, residual, max));
sum!(i32, |v, residual, max| T::from_clamped(v + residual, max));

/// Values of a block of [`Reconstructor::predict_samples`]: the prediction, then its neighbours.
const PREDICTED: usize = 32 * 32 + 2 * (4 * 32 + 1);

/// The prediction of a block, made by an encoder or by the decoder, or already in the picture.
#[derive(Clone, Copy)]
enum Prediction<'a> {
    Wide(&'a [i32]),
    Narrow(&'a [u16]),
    InPicture,
}

/// Sample storage abstraction shared between 8-bit (`u8`) and wide (`u16`) decoded pictures.
pub(crate) trait PlaneSample: Copy + Default + Send + Sync + 'static {
    fn to_i32(self) -> i32;
    fn from_clamped(v: i32, max: i32) -> Self;
    /// The sample of a prediction and of a residual, of at most `max`, less than 2^15.
    fn from_sum(prediction: u16, residual: i32, max: i32) -> Self;
    fn from_in_range(v: i32) -> Self;
    fn mid(bit_depth: u8) -> Self;
    fn from_u16_sample(v: u16) -> Self;
    fn sao_eo_row(dst: &mut [Self], src: &[Self], a: &[Self], b: &[Self], eo: [i16; 4], max: i32);
    /// Four samples, each in 16 bits.
    fn lanes(samples: &[Self; 4]) -> u64;
    /// Adds the offsets of four bands of samples from `band` on (§8.7.3.2).
    fn sao_bands(samples: &mut [Self], band: u8, offsets: [i16; 4], bit_depth: u8);
}

#[inline]
fn sao_eo_row_scalar<T: PlaneSample>(
    dst: &mut [T],
    src: &[T],
    a: &[T],
    b: &[T],
    eo: [i16; 4],
    max: i32,
) {
    let [e0, e1, e2, e3] = eo.map(i32::from);
    for (((d, &v), &av), &bv) in dst.iter_mut().zip(src).zip(a).zip(b) {
        let vi = v.to_i32();
        let ai = av.to_i32();
        let bi = bv.to_i32();
        let c =
            (i32::from(vi > ai) - i32::from(vi < ai)) + (i32::from(vi > bi) - i32::from(vi < bi));
        let mut off = 0i32;
        if c == -2 {
            off = e0;
        }
        if c == -1 {
            off = e1;
        }
        if c == 1 {
            off = e2;
        }
        if c == 2 {
            off = e3;
        }
        *d = T::from_clamped(vi + off, max);
    }
}

impl PlaneSample for u8 {
    #[inline(always)]
    fn to_i32(self) -> i32 {
        i32::from(self)
    }

    #[inline(always)]
    fn from_clamped(v: i32, _max: i32) -> Self {
        v.clamp(0, 255) as u8
    }

    #[inline(always)]
    fn from_sum(prediction: u16, residual: i32, _max: i32) -> Self {
        u16::from_sum(prediction, residual, 255) as u8
    }

    #[inline(always)]
    fn from_in_range(v: i32) -> Self {
        v as u8
    }

    #[inline(always)]
    fn mid(_bit_depth: u8) -> Self {
        128
    }

    #[inline(always)]
    fn from_u16_sample(v: u16) -> Self {
        v as u8
    }

    #[inline]
    fn sao_eo_row(dst: &mut [Self], src: &[Self], a: &[Self], b: &[Self], eo: [i16; 4], max: i32) {
        if max == 255 {
            if let (Ok(e0), Ok(e1), Ok(e2), Ok(e3)) = (
                i8::try_from(eo[0]),
                i8::try_from(eo[1]),
                i8::try_from(eo[2]),
                i8::try_from(eo[3]),
            ) {
                // Written for SSE2: no comparison without equality, no choice, and no signed
                // addition to unsigned bytes.
                for (((d, &v), &av), &bv) in dst.iter_mut().zip(src).zip(a).zip(b) {
                    let c = (i8::from(v >= av) - i8::from(v <= av))
                        + (i8::from(v >= bv) - i8::from(v <= bv));
                    let if_class = |class: i8, offset: i8| -i8::from(c == class) & offset;
                    let off =
                        if_class(-2, e0) | if_class(-1, e1) | if_class(1, e2) | if_class(2, e3);
                    *d = ((v ^ 128) as i8).saturating_add(off) as u8 ^ 128;
                }
                return;
            }
        }
        sao_eo_row_scalar(dst, src, a, b, eo, max);
    }

    #[inline(always)]
    fn lanes(samples: &[Self; 4]) -> u64 {
        let v = u64::from(u32::from_le_bytes(*samples));
        let v = (v | v << 16) & 0x0000_ffff_0000_ffff;
        (v | v << 8) & 0x00ff_00ff_00ff_00ff
    }

    fn sao_bands(samples: &mut [Self], band: u8, offsets: [i16; 4], _bit_depth: u8) {
        // Of 8 values each. Offsets are at most 7.
        let bands = [0, 1, 2, 3].map(|k| (band.wrapping_add(k) & 31) << 3);
        let offsets = offsets.map(|offset| offset as i8);
        for d in samples {
            let if_band = |k: usize| -i8::from(*d & !7 == bands[k]) & offsets[k];
            let offset = if_band(0) | if_band(1) | if_band(2) | if_band(3);
            *d = ((*d ^ 128) as i8).saturating_add(offset) as u8 ^ 128;
        }
    }
}

impl PlaneSample for u16 {
    #[inline(always)]
    fn to_i32(self) -> i32 {
        i32::from(self)
    }

    #[inline(always)]
    fn from_clamped(v: i32, max: i32) -> Self {
        v.clamp(0, max) as u16
    }

    #[inline(always)]
    fn from_sum(prediction: u16, residual: i32, max: i32) -> Self {
        // In 16 bits, the only size for which SSE2 has a minimum.
        let residual = residual.clamp(-32768, 32767) as i16;
        (prediction as i16)
            .saturating_add(residual)
            .clamp(0, max as i16) as u16
    }

    #[inline(always)]
    fn from_in_range(v: i32) -> Self {
        v as u16
    }

    #[inline(always)]
    fn mid(bit_depth: u8) -> Self {
        1u16 << (bit_depth - 1)
    }

    #[inline(always)]
    fn from_u16_sample(v: u16) -> Self {
        v
    }

    #[inline]
    fn sao_eo_row(dst: &mut [Self], src: &[Self], a: &[Self], b: &[Self], eo: [i16; 4], max: i32) {
        if max >= 1 << 14 {
            sao_eo_row_scalar(dst, src, a, b, eo, max);
            return;
        }
        let ([e0, e1, e2, e3], max) = (eo, max as i16);
        for (((d, &v), &av), &bv) in dst.iter_mut().zip(src).zip(a).zip(b) {
            let [v, a, b] = [v, av, bv].map(|v| v as i16);
            let c = (i16::from(v > a) - i16::from(v < a)) + (i16::from(v > b) - i16::from(v < b));
            let if_class = |class: i16, offset: i16| -i16::from(c == class) & offset;
            let off = if_class(-2, e0) | if_class(-1, e1) | if_class(1, e2) | if_class(2, e3);
            *d = (v + off).clamp(0, max) as u16;
        }
    }

    #[inline(always)]
    fn lanes(samples: &[Self; 4]) -> u64 {
        let samples = samples.iter().rev();
        samples.fold(0, |lanes, &v| lanes << 16 | u64::from(v))
    }

    fn sao_bands(samples: &mut [Self], band: u8, offsets: [i16; 4], bit_depth: u8) {
        let shift = bit_depth - 5;
        let bands = [0, 1, 2, 3].map(|k| u16::from(band.wrapping_add(k) & 31) << shift);
        let (mask, max) = (31 << shift, (1u32 << bit_depth) - 1);
        for d in samples {
            let if_band = |k: usize| -i16::from(*d & mask == bands[k]) & offsets[k];
            let offset = if_band(0) | if_band(1) | if_band(2) | if_band(3);
            *d = if max < 1 << 14 {
                (*d as i16 + offset).clamp(0, max as i16) as Self
            } else {
                (i32::from(*d) + i32::from(offset)).clamp(0, max as i32) as Self
            };
        }
    }
}

/// Conformance crop window of a decoded picture, in per-plane sample coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CropWindow {
    /// Left crop offset in samples for `[Y, Cb, Cr]`.
    pub x: [u32; 3],
    /// Top crop offset in samples for `[Y, Cb, Cr]`.
    pub y: [u32; 3],
    /// Cropped width in samples for `[Y, Cb, Cr]`.
    pub widths: [u32; 3],
    /// Cropped height in samples for `[Y, Cb, Cr]`.
    pub heights: [u32; 3],
}

impl CropWindow {
    /// Uncropped window covering all samples of `widths` × `heights`.
    pub fn full(widths: [u32; 3], heights: [u32; 3]) -> Self {
        Self {
            x: [0; 3],
            y: [0; 3],
            widths,
            heights,
        }
    }

    /// Conformance crop window derived from `sps.conf_win_offsets`.
    pub fn from_sps(widths: [u32; 3], heights: [u32; 3], sps: &Sps) -> Self {
        let (sw, sh) = sps.chroma_subsampling();
        let [l, r, t, b] = sps.conf_win_offsets;
        let mut out = Self {
            x: [0; 3],
            y: [0; 3],
            widths,
            heights,
        };
        for c in 0..3 {
            if widths[c] == 0 {
                out.x[c] = 0;
                out.y[c] = 0;
                out.widths[c] = 0;
                out.heights[c] = 0;
                continue;
            }
            let (fx, fy) = if c == 0 { (sw, sh) } else { (1, 1) };
            out.x[c] = l * fx;
            out.y[c] = t * fy;
            out.widths[c] = widths[c] - (l + r) * fx;
            out.heights[c] = heights[c] - (t + b) * fy;
        }
        out
    }
}

#[allow(clippy::too_many_arguments)]
fn reset_plane_storage<T: PlaneSample>(
    sps: &Sps,
    whole: bool,
    widths: &mut [u32; 3],
    heights: &mut [u32; 3],
    planes: &mut [Vec<T>; 3],
    bit_depth: &mut [u8; 2],
    chroma_format: &mut u8,
    full_range: &mut bool,
    matrix_coeffs: &mut u8,
) {
    let (w, h) = (
        sps.pic_width_in_luma_samples,
        sps.pic_height_in_luma_samples,
    );
    let (sw, sh) = sps.chroma_subsampling();
    // One of the colour planes coded apart is a monochrome picture.
    let (cw, ch) = if sps.chroma_array_type() == 0 {
        (0, 0)
    } else {
        (w / sw, h / sh)
    };
    *widths = [w, cw, cw];
    *heights = [h, ch, ch];
    let lens = [w * h, cw * ch, cw * ch].map(|len| len as usize);
    for (plane, len) in planes.iter_mut().zip(lens) {
        if whole && plane.capacity() < len {
            // These systems give zeroed memory for less than it costs to write it. Elsewhere, what a
            // program freed is written again: `grow` does it in the cache.
            *plane = if cfg!(any(target_vendor = "apple", windows)) {
                vec![T::default(); len]
            } else {
                Vec::with_capacity(len)
            };
        }
        // A picture is refused unless its blocks cover it: what the plane held is not cleared.
        plane.truncate(len);
    }
    *bit_depth = [sps.bit_depth_luma, sps.bit_depth_chroma];
    *chroma_format = sps.chroma_array_type();
    *full_range = sps.vui.as_ref().is_some_and(|v| v.video_full_range_flag);
    *matrix_coeffs = sps.vui.as_ref().map_or(2, |v| v.matrix_coeffs);
}

/// A decoded picture: three planes of samples (only the first one for monochrome).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frame {
    /// Width of each plane, in samples.
    pub widths: [u32; 3],
    /// Height of each plane, in samples.
    pub heights: [u32; 3],
    /// Samples, row-major, one `Vec` per plane.
    pub planes: [Vec<u16>; 3],
    /// Bit depth of luma and chroma samples.
    pub bit_depth: [u8; 2],
    /// `chroma_format_idc` (0 = monochrome, 1 = 4:2:0, 2 = 4:2:2, 3 = 4:4:4).
    pub chroma_format: u8,
    /// `video_full_range_flag` from the VUI (false when the VUI is absent).
    pub full_range: bool,
    /// `matrix_coeffs` from the VUI (2 = unspecified when absent).
    pub matrix_coeffs: u8,
}

impl Frame {
    pub(crate) fn reset(&mut self, sps: &Sps, whole: bool) {
        reset_plane_storage(
            sps,
            whole,
            &mut self.widths,
            &mut self.heights,
            &mut self.planes,
            &mut self.bit_depth,
            &mut self.chroma_format,
            &mut self.full_range,
            &mut self.matrix_coeffs,
        );
    }

    /// Uncropped conformance window covering all samples of `self`.
    pub fn full_window(&self) -> CropWindow {
        CropWindow::full(self.widths, self.heights)
    }

    /// Conformance crop window of `self` derived from `sps`.
    pub fn crop_window(&self, sps: &Sps) -> CropWindow {
        CropWindow::from_sps(self.widths, self.heights, sps)
    }

    /// Returns a copy cropped to the conformance window of `sps`.
    pub fn cropped(&self, sps: &Sps) -> Self {
        self.crop(self.crop_window(sps))
    }

    fn crop(&self, crop: CropWindow) -> Self {
        let mut out = Self::default();
        self.crop_into(crop, &mut out);
        out
    }

    /// [`cropped`](Self::cropped), in the same memory when only the last lines go.
    fn into_cropped(mut self, crop: CropWindow) -> Self {
        if crop.widths != self.widths || crop.y != [0; 3] {
            return self.crop(crop);
        }
        self.heights = crop.heights;
        for (c, plane) in self.planes.iter_mut().enumerate() {
            plane.truncate(crop.widths[c] as usize * crop.heights[c] as usize);
        }
        self
    }

    pub(crate) fn cropped_into(&self, sps: &Sps, out: &mut Self) {
        self.crop_into(self.crop_window(sps), out);
    }

    fn crop_into(&self, crop: CropWindow, out: &mut Self) {
        out.widths = crop.widths;
        out.heights = crop.heights;
        out.bit_depth = self.bit_depth;
        out.chroma_format = self.chroma_format;
        out.full_range = self.full_range;
        out.matrix_coeffs = self.matrix_coeffs;
        crop_planes(&self.planes, self.widths, &crop, &mut out.planes);
    }
}

/// Copies the samples of `planes` inside `crop`.
fn crop_planes<T: Copy>(
    planes: &[Vec<T>; 3],
    widths: [u32; 3],
    crop: &CropWindow,
    out: &mut [Vec<T>; 3],
) {
    for c in 0..3 {
        out[c].clear();
        if crop.widths[c] == 0 {
            continue;
        }
        let (x, w) = (crop.x[c] as usize, crop.widths[c] as usize);
        let (y, h) = (crop.y[c] as usize, crop.heights[c] as usize);
        out[c].reserve(w * h);
        for row in planes[c].chunks(widths[c] as usize).skip(y).take(h) {
            out[c].extend_from_slice(&row[x..x + w]);
        }
    }
}

/// An 8-bit decoded picture: three `u8` planes (halves memory bandwidth compared to [`Frame`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frame8 {
    /// Width of each plane, in samples.
    pub widths: [u32; 3],
    /// Height of each plane, in samples.
    pub heights: [u32; 3],
    /// Samples, row-major, one `Vec<u8>` per plane.
    pub planes: [Vec<u8>; 3],
    /// Bit depth of luma and chroma samples (always `[8, 8]`).
    pub bit_depth: [u8; 2],
    /// `chroma_format_idc` (0 = monochrome, 1 = 4:2:0, 2 = 4:2:2, 3 = 4:4:4).
    pub chroma_format: u8,
    /// `video_full_range_flag` from the VUI (false when the VUI is absent).
    pub full_range: bool,
    /// `matrix_coeffs` from the VUI (2 = unspecified when absent).
    pub matrix_coeffs: u8,
}

impl Frame8 {
    pub(crate) fn reset(&mut self, sps: &Sps, whole: bool) {
        reset_plane_storage(
            sps,
            whole,
            &mut self.widths,
            &mut self.heights,
            &mut self.planes,
            &mut self.bit_depth,
            &mut self.chroma_format,
            &mut self.full_range,
            &mut self.matrix_coeffs,
        );
    }

    /// Uncropped conformance window covering all samples of `self`.
    pub fn full_window(&self) -> CropWindow {
        CropWindow::full(self.widths, self.heights)
    }

    /// Conformance crop window of `self` derived from `sps`.
    pub fn crop_window(&self, sps: &Sps) -> CropWindow {
        CropWindow::from_sps(self.widths, self.heights, sps)
    }

    /// Copies the cropped region `crop` into a 16-bit [`Frame`] (for wide callers/tests).
    pub fn to_frame_cropped(&self, crop: CropWindow) -> Frame {
        let mut planes = [Vec::new(), Vec::new(), Vec::new()];
        for c in 0..3 {
            if crop.widths[c] == 0 {
                continue;
            }
            let src_w = self.widths[c] as usize;
            let (x0, y0) = (crop.x[c] as usize, crop.y[c] as usize);
            let (w, h) = (crop.widths[c] as usize, crop.heights[c] as usize);
            planes[c].reserve(w * h);
            for y in y0..y0 + h {
                let row = y * src_w + x0;
                planes[c].extend(self.planes[c][row..row + w].iter().copied().map(u16::from));
            }
        }
        Frame {
            widths: crop.widths,
            heights: crop.heights,
            planes,
            bit_depth: self.bit_depth,
            chroma_format: self.chroma_format,
            full_range: self.full_range,
            matrix_coeffs: self.matrix_coeffs,
        }
    }
}

/// A decoded picture, in the samples it was decoded in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DecodedFrame {
    /// 8-bit picture (`bit_depth == [8, 8]`).
    U8(Frame8),
    /// Any picture, 8-bit ones included.
    U16(Frame),
}

impl DecodedFrame {
    /// The part `crop` in 16-bit samples, whatever its bit depth.
    pub(crate) fn to_frame(&self, crop: CropWindow) -> Frame {
        match self {
            Self::U8(frame) => frame.to_frame_cropped(crop),
            Self::U16(frame) => frame.crop(crop),
        }
    }

    /// [`to_frame`](Self::to_frame), in the same memory if it can.
    pub(crate) fn into_frame(self, crop: CropWindow) -> Frame {
        match self {
            Self::U16(frame) => frame.into_cropped(crop),
            Self::U8(_) => self.to_frame(crop),
        }
    }

    pub(crate) fn samples(&self) -> Samples<'_> {
        match self {
            Self::U8(frame) => Samples::Narrow(frame),
            Self::U16(frame) => Samples::Whole(frame),
        }
    }

    pub(crate) fn view(&self) -> DecodedFrameView<'_> {
        match self {
            Self::U8(frame) => frame.view(frame.full_window()),
            Self::U16(frame) => frame.view(frame.full_window()),
        }
    }

    /// The conformance window of `sps`.
    pub(crate) fn crop_window(&self, sps: &Sps) -> CropWindow {
        match self {
            Self::U8(frame) => frame.crop_window(sps),
            Self::U16(frame) => frame.crop_window(sps),
        }
    }
}

/// Borrowed view of a decoded picture and its conformance crop window.
#[derive(Debug, Clone, Copy)]
pub enum DecodedFrameView<'a> {
    /// 8-bit picture (`bit_depth == [8, 8]`) stored directly in `u8` planes.
    U8(&'a Frame8, CropWindow),
    /// General picture (8–16 bit) stored in `u16` planes.
    U16(&'a Frame, CropWindow),
}

impl DecodedFrameView<'_> {
    /// Conformance crop window of this picture.
    pub fn crop(&self) -> CropWindow {
        match *self {
            Self::U8(_, crop) | Self::U16(_, crop) => crop,
        }
    }

    /// Cropped luma width in pixels.
    pub fn width(&self) -> u32 {
        self.crop().widths[0]
    }

    /// Cropped luma height in pixels.
    pub fn height(&self) -> u32 {
        self.crop().heights[0]
    }

    /// Bit depth of luma and chroma samples.
    pub fn bit_depth(&self) -> [u8; 2] {
        match *self {
            Self::U8(f, _) => f.bit_depth,
            Self::U16(f, _) => f.bit_depth,
        }
    }

    /// `chroma_format_idc` (0 = monochrome, 1 = 4:2:0, 2 = 4:2:2, 3 = 4:4:4).
    pub fn chroma_format(&self) -> u8 {
        match *self {
            Self::U8(f, _) => f.chroma_format,
            Self::U16(f, _) => f.chroma_format,
        }
    }

    /// `video_full_range_flag` from the VUI.
    pub fn full_range(&self) -> bool {
        match *self {
            Self::U8(f, _) => f.full_range,
            Self::U16(f, _) => f.full_range,
        }
    }

    /// `matrix_coeffs` from the VUI.
    pub fn matrix_coeffs(&self) -> u8 {
        match *self {
            Self::U8(f, _) => f.matrix_coeffs,
            Self::U16(f, _) => f.matrix_coeffs,
        }
    }
}

pub(crate) trait ReconFrame {
    type Sample: PlaneSample;
    fn widths(&self) -> &[u32; 3];
    fn heights(&self) -> &[u32; 3];
    fn bit_depth(&self) -> &[u8; 2];
    fn plane(&self, c: usize) -> &[Self::Sample];
    fn plane_mut(&mut self, c: usize) -> &mut [Self::Sample];
    fn planes_mut(&mut self) -> &mut [Vec<Self::Sample>; 3];
    /// Starts a picture, with room for the `whole` of it or for some rows, that follow each other.
    fn reset(&mut self, sps: &Sps, whole: bool);
    fn view(&self, crop: CropWindow) -> DecodedFrameView<'_>;
}

impl ReconFrame for Frame {
    type Sample = u16;
    fn widths(&self) -> &[u32; 3] {
        &self.widths
    }
    fn heights(&self) -> &[u32; 3] {
        &self.heights
    }
    fn bit_depth(&self) -> &[u8; 2] {
        &self.bit_depth
    }
    fn plane(&self, c: usize) -> &[u16] {
        &self.planes[c]
    }
    fn plane_mut(&mut self, c: usize) -> &mut [u16] {
        &mut self.planes[c]
    }
    fn planes_mut(&mut self) -> &mut [Vec<u16>; 3] {
        &mut self.planes
    }
    fn reset(&mut self, sps: &Sps, whole: bool) {
        Frame::reset(self, sps, whole);
    }
    fn view(&self, crop: CropWindow) -> DecodedFrameView<'_> {
        DecodedFrameView::U16(self, crop)
    }
}

impl ReconFrame for Frame8 {
    type Sample = u8;
    fn widths(&self) -> &[u32; 3] {
        &self.widths
    }
    fn heights(&self) -> &[u32; 3] {
        &self.heights
    }
    fn bit_depth(&self) -> &[u8; 2] {
        &self.bit_depth
    }
    fn plane(&self, c: usize) -> &[u8] {
        &self.planes[c]
    }
    fn plane_mut(&mut self, c: usize) -> &mut [u8] {
        &mut self.planes[c]
    }
    fn planes_mut(&mut self) -> &mut [Vec<u8>; 3] {
        &mut self.planes
    }
    fn reset(&mut self, sps: &Sps, whole: bool) {
        Frame8::reset(self, sps, whole);
    }
    fn view(&self, crop: CropWindow) -> DecodedFrameView<'_> {
        DecodedFrameView::U8(self, crop)
    }
}

/// A picture that sequences decode, with the memory that goes from one to the next.
pub(crate) trait SequenceFrame: ReconFrame + Default {
    /// Starts a picture, with room for the `whole` of it or for some rows.
    fn begin<'a>(
        sps: &'a Sps,
        pps: &'a Pps,
        buf: &mut SequenceBuffers,
        whole: bool,
    ) -> Reconstructor<'a, Self>;
    /// Filters the picture and leaves it in `buf`.
    fn end(recon: Reconstructor<'_, Self>, skip_filters: bool, buf: &mut SequenceBuffers);
}

/// Memory of a picture for the next one on the same thread.
#[derive(Debug, Default)]
pub(crate) struct SequenceBuffers {
    pub(crate) recon: ReconstructorBuffers,
    pub(crate) frame8: Frame8,
    sao_scratch8: Vec<u8>,
}

impl SequenceFrame for Frame {
    fn begin<'a>(
        sps: &'a Sps,
        pps: &'a Pps,
        buf: &mut SequenceBuffers,
        whole: bool,
    ) -> Reconstructor<'a, Self> {
        Reconstructor::from_unset(sps, pps, std::mem::take(&mut buf.recon), None, whole)
    }
    fn end(recon: Reconstructor<'_, Self>, skip_filters: bool, buf: &mut SequenceBuffers) {
        buf.recon = recon.finish_into_buffers(skip_filters);
    }
}

impl SequenceFrame for Frame8 {
    fn begin<'a>(
        sps: &'a Sps,
        pps: &'a Pps,
        buf: &mut SequenceBuffers,
        whole: bool,
    ) -> Reconstructor<'a, Self> {
        let SequenceBuffers {
            recon,
            frame8,
            sao_scratch8,
        } = std::mem::take(buf);
        Reconstructor::from_unset_8(sps, pps, frame8, sao_scratch8, recon, None, whole)
    }
    fn end(recon: Reconstructor<'_, Self>, skip_filters: bool, buf: &mut SequenceBuffers) {
        (buf.frame8, buf.sao_scratch8, buf.recon) =
            recon.finish_into_buffers_8(skip_filters, Frame::default(), Vec::new());
    }
}

/// `intraPredAngle` for modes 2..=34 (Table 8-4).
const INTRA_PRED_ANGLE: [i32; 33] = [
    32, 26, 21, 17, 13, 9, 5, 2, 0, -2, -5, -9, -13, -17, -21, -26, -32, -26, -21, -17, -13, -9,
    -5, -2, 0, 2, 5, 9, 13, 17, 21, 26, 32,
];

/// `invAngle` for modes 11..=25 (Table 8-5).
const INV_ANGLE: [i32; 15] = [
    -4096, -1638, -910, -630, -482, -390, -315, -256, -315, -390, -482, -630, -910, -1638, -4096,
];

/// For the modes 11 to 25, the neighbours of the other side before the corner that a 4×4 block may
/// read, the furthest first, as distances from the corner. Those that it does not read are cut to 4.
const SQUARE_SIDES: [[u8; 3]; 16] = {
    let mut sides = [[1; 3]; 16];
    let mut i = 0;
    while i < 3 * INV_ANGLE.len() {
        let at = ((i % 3) as i32 - 3) * INV_ANGLE[i / 3] + 128;
        sides[i / 3][i % 3] = if at < 4 << 8 { (at >> 8) as u8 } else { 4 };
        i += 1;
    }
    sides
};

/// Magnitudes of the 32-point DCT coefficients, indexed by `a = k(2n+1) mod 128` folded to 0..=32.
const DCT_C: [i32; 33] = [
    64, 90, 90, 90, 89, 88, 87, 85, 83, 82, 80, 78, 75, 73, 70, 67, 64, 61, 57, 54, 50, 46, 43, 38,
    36, 31, 25, 22, 18, 13, 9, 4, 0,
];

/// `transMatrix` coefficient for frequency `k` and position `n` of the 32-point DCT (§8.6.4.2).
const fn dct_coef(k: usize, n: usize) -> i32 {
    if k == 0 {
        return 64;
    }
    let a = (k * (2 * n + 1)) % 128;
    match a {
        0..=32 => DCT_C[a],
        33..=64 => -DCT_C[64 - a],
        65..=96 => -DCT_C[a - 64],
        _ => DCT_C[128 - a],
    }
}

/// The 32-point DCT matrix, `DCT32[k][n]`; smaller sizes use every `32 / size`-th row.
pub const DCT32: [[i32; 32]; 32] = {
    let mut m = [[0; 32]; 32];
    let mut k = 0;
    while k < 32 {
        let mut n = 0;
        while n < 32 {
            m[k][n] = dct_coef(k, n);
            n += 1;
        }
        k += 1;
    }
    m
};

/// 4×4 DST-VII used for intra luma 4×4 blocks (8-317).
pub const DST4: [[i32; 4]; 4] = [
    [29, 55, 74, 84],
    [74, 74, 0, -74],
    [84, -29, -74, 55],
    [55, -84, 74, -29],
];

/// The `N`-point DCT matrix: rows `k * 32 / N` of [`DCT32`], first `N` columns.
const fn dct_matrix<const N: usize>() -> [[i32; N]; N] {
    let mut m = [[0; N]; N];
    let mut k = 0;
    while k < N {
        let mut n = 0;
        while n < N {
            m[k][n] = DCT32[k * (32 / N)][n];
            n += 1;
        }
        k += 1;
    }
    m
}

const DCT4: [[i32; 4]; 4] = dct_matrix();
const DCT8: [[i32; 8]; 8] = dct_matrix();
const DCT16: [[i32; 16]; 16] = dct_matrix();

/// Direct matrix-vector reference for a 1-D inverse transform (§8.6.4.2), used in unit tests
/// to validate the factored butterfly and 4-column kernels.
#[cfg(test)]
fn reference_transform_1d<const N: usize>(
    matrix: &[[i32; N]; N],
    coeffs: &[i32; N],
    limit: usize,
) -> [i32; N] {
    let mut out = [0i32; N];
    for (k, &coeff) in coeffs.iter().enumerate().take(limit.min(N)) {
        for (dst, &basis) in out.iter_mut().zip(&matrix[k]) {
            *dst += basis * coeff;
        }
    }
    out
}

/// Odd half of the `N`-point DCT matrix: `odd[i][j] = DCT_N[2i + 1][j]` for `j < N / 2`,
/// the rows that the partial butterfly multiplies by the odd coefficients.
const fn odd_rows<const N: usize, const H: usize>() -> [[i32; H]; H] {
    let mut m = [[0i32; H]; H];
    let mut i = 0;
    while i < H {
        let mut j = 0;
        while j < H {
            m[i][j] = DCT32[(2 * i + 1) * (32 / N)][j];
            j += 1;
        }
        i += 1;
    }
    m
}

const ODD8: [[i32; 4]; 4] = odd_rows::<8, 4>();
const ODD16: [[i32; 8]; 8] = odd_rows::<16, 8>();
const ODD32: [[i32; 16]; 16] = odd_rows::<32, 16>();

/// One butterfly level of the inverse DCT: the `N`-point output from the `N / 2`-point
/// inverse of the even coefficients (`even`) and the odd coefficients of `src`, of which the
/// first `terms` entries may be non-zero.
///
/// The DCT basis is symmetric, `DCT_N[k][N - 1 - n] = (-1)^k DCT_N[k][n]`, and its even rows
/// are the `N / 2`-point basis. So with `E` the even part and `O` the odd part of
/// `sum_k DCT_N[k][n] * src[k]`, the outputs are `E[n] + O[n]` and `E[n] - O[n]` mirrored:
/// the same integer sums as the matrix product, regrouped, so the result is identical.
#[inline]
fn butterfly<const N: usize, const H: usize>(
    odd: &[[i32; H]; H],
    even: [i32; H],
    src: &[i32; N],
    terms: usize,
) -> [i32; N] {
    let mut o = [0i32; H];
    for (i, row) in odd.iter().enumerate().take(terms.min(N) / 2) {
        let c = src[2 * i + 1];
        if c == 0 {
            continue;
        }
        for j in 0..H {
            o[j] += row[j] * c;
        }
    }
    let mut out = [0i32; N];
    for j in 0..H {
        out[j] = even[j] + o[j];
        out[N - 1 - j] = even[j] - o[j];
    }
    out
}

/// `[x]` stores the four columns `c0..c3` at index `x`.
#[inline]
fn idct4(src: &[i32; 4], terms: usize) -> [i32; 4] {
    let s0 = if terms > 0 { src[0] } else { 0 };
    let s1 = if terms > 1 { src[1] } else { 0 };
    let s2 = if terms > 2 { src[2] } else { 0 };
    let s3 = if terms > 3 { src[3] } else { 0 };
    let (e0, e1) = (64 * (s0 + s2), 64 * (s0 - s2));
    let (o0, o1) = (83 * s1 + 36 * s3, 36 * s1 - 83 * s3);
    [e0 + o0, e1 + o1, e1 - o1, e0 - o0]
}

/// 4×4 inverse DST-VII by partial factorization (7 multiplications instead of 16).
#[inline]
fn idst4(src: &[i32; 4], terms: usize) -> [i32; 4] {
    let a = if terms > 0 { src[0] } else { 0 };
    let b = if terms > 1 { src[1] } else { 0 };
    let c = if terms > 2 { src[2] } else { 0 };
    let d = if terms > 3 { src[3] } else { 0 };
    let c0 = a + c;
    let c1 = c + d;
    let c2 = a - d;
    let c3 = 74 * b;
    [
        29 * c0 + 55 * c1 + c3,
        55 * c2 - 29 * c1 + c3,
        74 * (a - c + d),
        55 * c0 + 29 * c2 - c3,
    ]
}

#[inline]
fn idct8(src: &[i32; 8], terms: usize) -> [i32; 8] {
    let t = terms.min(8).div_ceil(2);
    let e = [src[0], src[2], src[4], src[6]];
    butterfly(&ODD8, idct4(&e, t), src, terms)
}

#[inline]
fn idct16(src: &[i32; 16], terms: usize) -> [i32; 16] {
    let t = terms.min(16).div_ceil(2);
    let e = [
        src[0], src[2], src[4], src[6], src[8], src[10], src[12], src[14],
    ];
    butterfly(&ODD16, idct8(&e, t), src, terms)
}

#[inline]
fn idct32(src: &[i32; 32], terms: usize) -> [i32; 32] {
    let t = terms.min(32).div_ceil(2);
    let mut e = [0i32; 16];
    for (dst, s) in e.iter_mut().zip(src.chunks_exact(2)) {
        *dst = s[0];
    }
    butterfly(&ODD32, idct16(&e, t), src, terms)
}

/// One 1-D inverse DCT stage of size `N`, by partial butterfly (equivalent to the full §8.6.4.2
/// matrix product with about half the multiplications).
#[inline]
fn idct_1d<const N: usize>(src: &[i32; N], terms: usize) -> [i32; N] {
    let mut out = [0i32; N];
    match N {
        4 => out.copy_from_slice(&idct4(src[..].try_into().expect("N = 4"), terms)),
        8 => out.copy_from_slice(&idct8(src[..].try_into().expect("N = 8"), terms)),
        16 => out.copy_from_slice(&idct16(src[..].try_into().expect("N = 16"), terms)),
        _ => out.copy_from_slice(&idct32(src[..].try_into().expect("N = 32"), terms)),
    }
    out
}

/// One 4-lane vector across four adjacent columns or rows of a transform pass.
type V4 = [i32; 4];

#[inline(always)]
fn vadd(a: V4, b: V4) -> V4 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3]]
}

#[inline(always)]
fn vsub(a: V4, b: V4) -> V4 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2], a[3] - b[3]]
}

#[inline(always)]
fn vmul(a: V4, k: i32) -> V4 {
    [a[0] * k, a[1] * k, a[2] * k, a[3] * k]
}

#[inline(always)]
fn vmla(acc: V4, a: V4, k: i32) -> V4 {
    [
        acc[0] + a[0] * k,
        acc[1] + a[1] * k,
        acc[2] + a[2] * k,
        acc[3] + a[3] * k,
    ]
}

#[inline(always)]
fn vclip16(a: V4) -> V4 {
    [
        ((a[0] + 64) >> 7).clamp(-32768, 32767),
        ((a[1] + 64) >> 7).clamp(-32768, 32767),
        ((a[2] + 64) >> 7).clamp(-32768, 32767),
        ((a[3] + 64) >> 7).clamp(-32768, 32767),
    ]
}

#[inline(always)]
fn vshift(a: V4, rnd: i32, shift: i32) -> V4 {
    [
        (a[0] + rnd) >> shift,
        (a[1] + rnd) >> shift,
        (a[2] + rnd) >> shift,
        (a[3] + rnd) >> shift,
    ]
}

#[inline(always)]
fn transpose4x4(r: [V4; 4]) -> [V4; 4] {
    [
        [r[0][0], r[1][0], r[2][0], r[3][0]],
        [r[0][1], r[1][1], r[2][1], r[3][1]],
        [r[0][2], r[1][2], r[2][2], r[3][2]],
        [r[0][3], r[1][3], r[2][3], r[3][3]],
    ]
}

#[inline]
fn butterfly_x4<const N: usize, const H: usize>(
    odd: &[[i32; H]; H],
    even: [V4; H],
    src: &[V4],
    terms: usize,
) -> [V4; N] {
    let odd_terms = terms.min(N) / 2;
    if odd_terms == 0 {
        let mut out = [[0i32; 4]; N];
        for j in 0..H {
            out[j] = even[j];
            out[N - 1 - j] = even[j];
        }
        return out;
    }
    let mut out = [[0i32; 4]; N];
    for j in 0..H {
        let mut acc = [0i32; 4];
        for i in 0..odd_terms {
            acc = vmla(acc, src[2 * i + 1], odd[i][j]);
        }
        out[j] = vadd(even[j], acc);
        out[N - 1 - j] = vsub(even[j], acc);
    }
    out
}

#[inline]
fn idct4_x4(src: &[V4], terms: usize) -> [V4; 4] {
    if terms == 0 {
        return [[0i32; 4]; 4];
    }
    if terms == 1 {
        return [vmul(src[0], 64); 4];
    }
    let z = [0i32; 4];
    let s0 = src[0];
    let s1 = src[1];
    let s2 = if terms > 2 { src[2] } else { z };
    let s3 = if terms > 3 { src[3] } else { z };
    let (e0, e1) = (vmul(vadd(s0, s2), 64), vmul(vsub(s0, s2), 64));
    let o0 = vmla(vmul(s1, 83), s3, 36);
    let o1 = vsub(vmul(s1, 36), vmul(s3, 83));
    [vadd(e0, o0), vadd(e1, o1), vsub(e1, o1), vsub(e0, o0)]
}

#[inline]
fn idct8_x4(src: &[V4], terms: usize) -> [V4; 8] {
    if terms == 0 {
        return [[0i32; 4]; 8];
    }
    if terms == 1 {
        return [vmul(src[0], 64); 8];
    }
    let t = terms.min(8).div_ceil(2);
    let e = [src[0], src[2], src[4], src[6]];
    butterfly_x4(&ODD8, idct4_x4(&e, t), src, terms)
}

#[inline]
fn idct16_x4(src: &[V4], terms: usize) -> [V4; 16] {
    if terms == 0 {
        return [[0i32; 4]; 16];
    }
    if terms == 1 {
        return [vmul(src[0], 64); 16];
    }
    let t = terms.min(16).div_ceil(2);
    let mut e = [[0i32; 4]; 8];
    for i in 0..t {
        e[i] = src[2 * i];
    }
    butterfly_x4(&ODD16, idct8_x4(&e, t), src, terms)
}

#[inline]
fn idct32_x4(src: &[V4], terms: usize) -> [V4; 32] {
    if terms == 0 {
        return [[0i32; 4]; 32];
    }
    if terms == 1 {
        return [vmul(src[0], 64); 32];
    }
    let t = terms.min(32).div_ceil(2);
    let mut e = [[0i32; 4]; 16];
    for i in 0..t {
        e[i] = src[2 * i];
    }
    butterfly_x4(&ODD32, idct16_x4(&e, t), src, terms)
}

trait Idct4Col<const N: usize> {
    fn idct_x4(src: &[V4], terms: usize) -> [V4; N];
}

struct IdctDispatch;

impl Idct4Col<8> for IdctDispatch {
    #[inline(always)]
    fn idct_x4(src: &[V4], terms: usize) -> [V4; 8] {
        idct8_x4(src, terms)
    }
}

impl Idct4Col<16> for IdctDispatch {
    #[inline(always)]
    fn idct_x4(src: &[V4], terms: usize) -> [V4; 16] {
        idct16_x4(src, terms)
    }
}

impl Idct4Col<32> for IdctDispatch {
    #[inline(always)]
    fn idct_x4(src: &[V4], terms: usize) -> [V4; 32] {
        idct32_x4(src, terms)
    }
}

#[inline]
fn load_col_tile<const N: usize>(b: &[i32], x: usize, rows: usize, cols: usize, out: &mut [V4; N]) {
    let rem = cols - x;
    if rem >= 4 {
        for j in 0..rows {
            let row = &b[j * N + x..j * N + x + 4];
            out[j] = [row[0], row[1], row[2], row[3]];
        }
    } else {
        for j in 0..rows {
            let row = &b[j * N + x..j * N + x + rem];
            let mut v = [0i32; 4];
            v[..rem].copy_from_slice(row);
            out[j] = v;
        }
    }
}

#[inline]
fn inverse_2d_dct_x4<const N: usize, R: Residual>(
    b: &[i32],
    g: &mut [i32],
    rows: usize,
    cols: usize,
    bd_shift: i32,
    out: &mut [R],
) where
    IdctDispatch: Idct4Col<N>,
{
    let rnd = 1 << (bd_shift - 1);
    // Column pass: 4 columns at a time, storing transposed 4×4 blocks so row strips are contiguous.
    let mut col_vecs = [[0i32; 4]; N];
    for x in (0..cols).step_by(4) {
        load_col_tile::<N>(b, x, rows, cols, &mut col_vecs);
        let e = IdctDispatch::idct_x4(&col_vecs, rows);
        for y0 in (0..N).step_by(4) {
            let tile = transpose4x4([
                vclip16(e[y0]),
                vclip16(e[y0 + 1]),
                vclip16(e[y0 + 2]),
                vclip16(e[y0 + 3]),
            ]);
            let take_cols = (cols - x).min(4);
            for (r, tv) in tile.iter().take(take_cols).enumerate() {
                g[(x + r) * N + y0..(x + r) * N + y0 + 4].copy_from_slice(tv);
            }
        }
    }
    // Row pass: 4 rows at a time, writing transposed 4×4 blocks to `out`.
    let mut row_vecs = [[0i32; 4]; N];
    for y0 in (0..N).step_by(4) {
        for k in 0..cols {
            let s = &g[k * N + y0..k * N + y0 + 4];
            row_vecs[k] = [s[0], s[1], s[2], s[3]];
        }
        let r = IdctDispatch::idct_x4(&row_vecs, cols);
        for x0 in (0..N).step_by(4) {
            let tile = transpose4x4([
                vshift(r[x0], rnd, bd_shift),
                vshift(r[x0 + 1], rnd, bd_shift),
                vshift(r[x0 + 2], rnd, bd_shift),
                vshift(r[x0 + 3], rnd, bd_shift),
            ]);
            out[y0 * N + x0..y0 * N + x0 + 4].copy_from_slice(&tile[0].map(R::new));
            out[(y0 + 1) * N + x0..(y0 + 1) * N + x0 + 4].copy_from_slice(&tile[1].map(R::new));
            out[(y0 + 2) * N + x0..(y0 + 2) * N + x0 + 4].copy_from_slice(&tile[2].map(R::new));
            out[(y0 + 3) * N + x0..(y0 + 3) * N + x0 + 4].copy_from_slice(&tile[3].map(R::new));
        }
    }
}

#[inline]
fn inverse_1d_scalar<const N: usize, const FLAT_ROW: bool>(
    src: &[i32; N],
    terms: usize,
) -> [i32; N] {
    if FLAT_ROW {
        idct_1d::<N>(src, terms)
    } else {
        let mut out = [0i32; N];
        out[..4].copy_from_slice(&idst4(src[..4].try_into().expect("N = 4"), terms));
        out
    }
}

fn inverse_2d_scalar<const N: usize, const FLAT_ROW: bool, R: Residual>(
    b: &[i32],
    g: &mut [i32],
    rows: usize,
    cols: usize,
    bd_shift: i32,
    out: &mut [R],
) {
    let rnd = 1 << (bd_shift - 1);
    let mut col = [0i32; N];
    for x in 0..cols {
        for j in 0..rows {
            col[j] = b[j * N + x];
        }
        let e = inverse_1d_scalar::<N, FLAT_ROW>(&col, rows);
        for y in 0..N {
            g[y * N + x] = ((e[y] + 64) >> 7).clamp(-32768, 32767);
        }
    }
    for (grow, o) in g.chunks_exact(N).zip(out.chunks_exact_mut(N)) {
        let r = inverse_1d_scalar::<N, FLAT_ROW>(grow.try_into().expect("N elements"), cols);
        for (dst, &val) in o.iter_mut().zip(&r) {
            *dst = R::new((val + rnd) >> bd_shift);
        }
    }
}

fn idct4_i64(src: &[i64; 4], terms: usize) -> [i64; 4] {
    let s0 = if terms > 0 { src[0] } else { 0 };
    let s1 = if terms > 1 { src[1] } else { 0 };
    let s2 = if terms > 2 { src[2] } else { 0 };
    let s3 = if terms > 3 { src[3] } else { 0 };
    let (e0, e1) = (64 * (s0 + s2), 64 * (s0 - s2));
    let (o0, o1) = (83 * s1 + 36 * s3, 36 * s1 - 83 * s3);
    [e0 + o0, e1 + o1, e1 - o1, e0 - o0]
}

fn idst4_i64(src: &[i64; 4], terms: usize) -> [i64; 4] {
    let a = if terms > 0 { src[0] } else { 0 };
    let b = if terms > 1 { src[1] } else { 0 };
    let c = if terms > 2 { src[2] } else { 0 };
    let d = if terms > 3 { src[3] } else { 0 };
    let c0 = a + c;
    let c1 = c + d;
    let c2 = a - d;
    let c3 = 74 * b;
    [
        29 * c0 + 55 * c1 + c3,
        55 * c2 - 29 * c1 + c3,
        74 * (a - c + d),
        55 * c0 + 29 * c2 - c3,
    ]
}

fn butterfly_i64<const N: usize, const H: usize>(
    odd: &[[i32; H]; H],
    even: [i64; H],
    src: &[i64; N],
    terms: usize,
) -> [i64; N] {
    let mut o = [0i64; H];
    for (i, row) in odd.iter().enumerate().take(terms.min(N) / 2) {
        let c = src[2 * i + 1];
        if c == 0 {
            continue;
        }
        for j in 0..H {
            o[j] += i64::from(row[j]) * c;
        }
    }
    let mut out = [0i64; N];
    for j in 0..H {
        out[j] = even[j] + o[j];
        out[N - 1 - j] = even[j] - o[j];
    }
    out
}

fn idct8_i64(src: &[i64; 8], terms: usize) -> [i64; 8] {
    let t = terms.min(8).div_ceil(2);
    let e = [src[0], src[2], src[4], src[6]];
    butterfly_i64(&ODD8, idct4_i64(&e, t), src, terms)
}

fn idct16_i64(src: &[i64; 16], terms: usize) -> [i64; 16] {
    let t = terms.min(16).div_ceil(2);
    let e = [
        src[0], src[2], src[4], src[6], src[8], src[10], src[12], src[14],
    ];
    butterfly_i64(&ODD16, idct8_i64(&e, t), src, terms)
}

fn idct32_i64(src: &[i64; 32], terms: usize) -> [i64; 32] {
    let t = terms.min(32).div_ceil(2);
    let mut e = [0i64; 16];
    for (dst, s) in e.iter_mut().zip(src.chunks_exact(2)) {
        *dst = s[0];
    }
    butterfly_i64(&ODD32, idct16_i64(&e, t), src, terms)
}

fn inverse_1d_i64<const N: usize, const FLAT_ROW: bool>(src: &[i64; N], terms: usize) -> [i64; N] {
    if !FLAT_ROW {
        let mut out = [0i64; N];
        out[..4].copy_from_slice(&idst4_i64(src[..4].try_into().expect("N = 4"), terms));
        return out;
    }
    let mut out = [0i64; N];
    match N {
        4 => out.copy_from_slice(&idct4_i64(src[..].try_into().expect("N = 4"), terms)),
        8 => out.copy_from_slice(&idct8_i64(src[..].try_into().expect("N = 8"), terms)),
        16 => out.copy_from_slice(&idct16_i64(src[..].try_into().expect("N = 16"), terms)),
        _ => out.copy_from_slice(&idct32_i64(src[..].try_into().expect("N = 32"), terms)),
    }
    out
}

/// 64-bit 2-D inverse transform used when `extended_precision_processing_flag` widens `CoeffMin..=CoeffMax`
/// beyond 16-bit signed (`log2TransformRange > 15`).
#[allow(clippy::too_many_arguments)]
fn inverse_2d_extended<const N: usize, const FLAT_ROW: bool>(
    d: &[i32],
    g: &mut [i32],
    rows: usize,
    cols: usize,
    bd_shift: i32,
    coeff_min: i64,
    coeff_max: i64,
    out: &mut [i32],
) {
    let (rows, cols) = (rows.min(N), cols.min(N));
    let rnd = if bd_shift > 0 {
        1i64 << (bd_shift - 1)
    } else {
        0
    };
    let mut col = [0i64; N];
    for x in 0..cols {
        for j in 0..rows {
            col[j] = i64::from(d[j * N + x]);
        }
        let e = inverse_1d_i64::<N, FLAT_ROW>(&col, rows);
        for y in 0..N {
            g[y * N + x] = ((e[y] + 64) >> 7).clamp(coeff_min, coeff_max) as i32;
        }
    }
    let mut grow = [0i64; N];
    for (g_slice, o) in g[..N * N]
        .chunks_exact(N)
        .zip(out[..N * N].chunks_exact_mut(N))
    {
        for (dst, &v) in grow.iter_mut().zip(g_slice) {
            *dst = i64::from(v);
        }
        let r = inverse_1d_i64::<N, FLAT_ROW>(&grow, cols);
        for (dst, &val) in o.iter_mut().zip(&r) {
            *dst = ((val + rnd) >> bd_shift) as i32;
        }
    }
}

/// 2-D inverse transform (§8.6.4.2) of an `N`×`N` block (`N` in `{4, 8, 16, 32}`) whose
/// non-zero scaled coefficients lie in `rows`×`cols`, dispatching sparse/4×4 blocks to their own
/// kernels and dense `N >= 8` blocks (`cols >= 3`) to 4-column vectorized kernels.
fn inverse_2d<const N: usize, const FLAT_ROW: bool, R: Residual>(
    m: &[[i32; N]; N],
    d: &[i32],
    g: &mut [i32],
    rows: usize,
    cols: usize,
    bd_shift: i32,
    out: &mut [R],
) {
    let (rows, cols) = (rows.min(N), cols.min(N));
    let b = &d[..N * N];
    let out = &mut out[..N * N];
    let rnd = 1 << (bd_shift - 1);
    if FLAT_ROW && rows == 1 && cols == 1 {
        let g0 = ((64 * b[0] + 64) >> 7).clamp(-32768, 32767);
        out.fill(R::new((64 * g0 + rnd) >> bd_shift));
        return;
    }
    if FLAT_ROW && rows == 1 {
        let mut stage1 = [0i32; N];
        for k in 0..cols {
            stage1[k] = ((64 * b[k] + 64) >> 7).clamp(-32768, 32767);
        }
        let residual = idct_1d::<N>(&stage1, cols).map(|s| R::new((s + rnd) >> bd_shift));
        for dst_row in out.as_chunks_mut::<N>().0 {
            *dst_row = residual;
        }
        return;
    }
    if FLAT_ROW && cols == 1 {
        let mut col = [0i32; N];
        for j in 0..rows {
            col[j] = b[j * N];
        }
        let e = idct_1d::<N>(&col, rows);
        for (&ev, o) in e.iter().zip(out.chunks_exact_mut(N)) {
            let g0 = ((ev + 64) >> 7).clamp(-32768, 32767);
            o.fill(R::new((64 * g0 + rnd) >> bd_shift));
        }
        return;
    }
    if FLAT_ROW && cols == 2 {
        // Every row is a sum of the first two basis rows, common in coarse pictures.
        let mut col = [[0i32; N]; 2];
        for (j, row) in b.chunks_exact(N).take(rows).enumerate() {
            (col[0][j], col[1][j]) = (row[0], row[1]);
        }
        let [even, odd] =
            col.map(|c| idct_1d::<N>(&c, rows).map(|v| ((v + 64) >> 7).clamp(-32768, 32767)));
        for ((o, even), odd) in out.as_chunks_mut::<N>().0.iter_mut().zip(even).zip(odd) {
            // Clamped above: a product of 16 bits costs much less than one of 32 with SSE2.
            let odd = odd as i16;
            for x in 0..N {
                let product = i32::from(odd) * i32::from(m[1][x] as i16);
                o[x] = R::new((64 * even + product + rnd) >> bd_shift);
            }
        }
        return;
    }
    if N == 4 {
        let g = &mut g[..N * N];
        inverse_2d_scalar::<N, FLAT_ROW, R>(b, g, rows, cols, bd_shift, out);
        return;
    }
    if cfg!(target_arch = "x86_64") {
        match N {
            8 => pairs::inverse_2d::<8, R>(b, rows, cols, bd_shift, out),
            16 => pairs::inverse_2d::<16, R>(b, rows, cols, bd_shift, out),
            _ => pairs::inverse_2d::<32, R>(b, rows, cols, bd_shift, out),
        }
        return;
    }
    let g = &mut g[..N * N];
    match N {
        8 => inverse_2d_dct_x4::<8, R>(b, g, rows, cols, bd_shift, out),
        16 => inverse_2d_dct_x4::<16, R>(b, g, rows, cols, bd_shift, out),
        _ => inverse_2d_dct_x4::<32, R>(b, g, rows, cols, bd_shift, out),
    }
}

/// Position in the up-right diagonal scan of each raster position of an `N`×`N` block, for
/// looking up scaling list coefficients (stored in scan order).
const fn diagonal_index<const N: usize, const NN: usize>() -> [u8; NN] {
    let mut index = [0u8; NN];
    let (mut i, mut x, mut y) = (0, 0usize, 0usize);
    // §6.5.3: walk the anti-diagonals from bottom-left to top-right.
    while i < NN {
        while y < N && x < N {
            index[y * N + x] = i as u8;
            i += 1;
            if y == 0 {
                break;
            }
            y -= 1;
            x += 1;
        }
        let d = x + y + 1;
        y = if d < N { d } else { N - 1 };
        x = d - y;
    }
    index
}

const DIAGONAL_INDEX_4: [u8; 16] = diagonal_index::<4, 16>();
const DIAGONAL_INDEX_8: [u8; 64] = diagonal_index::<8, 64>();

/// Scaling factors `m` of every block size and matrix (§8.6.4.1), row after row: those of `n`×`n`
/// blocks for `matrix_id` start at [`factors_start`].
fn scaling_factors(list: &ScalingList, out: &mut Vec<u8>) {
    out.clear();
    for size_id in 0..4 {
        for matrix_id in 0..6 {
            let factors = &list.lists[size_id][matrix_id];
            let start = out.len();
            if size_id == 0 {
                out.extend(DIAGONAL_INDEX_4.map(|i| factors[usize::from(i)]));
                continue;
            }
            let ratio = 1 << (size_id - 1); // 1 for 8×8, 2 for 16×16, 4 for 32×32
            for row in DIAGONAL_INDEX_8.chunks_exact(8) {
                let first = out.len();
                for &i in row {
                    out.extend(std::iter::repeat_n(factors[usize::from(i)], ratio));
                }
                for _ in 1..ratio {
                    out.extend_from_within(first..first + 8 * ratio);
                }
            }
            if size_id >= 2 {
                out[start] = list.dc[size_id - 2][matrix_id];
            }
        }
    }
}

fn factors_start(n: usize, matrix_id: usize) -> usize {
    // 6 matrices of each smaller size come first: 16 + 64 + … = (n² - 16) / 3.
    2 * (n * n - 16) + matrix_id * n * n
}

/// Directional prediction (§8.4.4.2.6) of an `N`×`N` block from `refs`, its `4 * N + 1` neighbours.
fn predict_angular<const N: usize, V: Sum>(refs: &[V], mode: u8, pred: &mut [V]) {
    let angle = INTRA_PRED_ANGLE[usize::from(mode) - 2];
    let vertical = mode >= 18;
    let refs = &refs[..4 * N + 1];
    // Lines run along the prediction direction: rows for vertical modes. They are computed one
    // after the other (vectorizable), then transposed for horizontal modes.
    if vertical && angle >= 0 {
        predict_lines::<N, V>(refs, 2 * N, angle, false, pred);
        return;
    }
    // The neighbours along the lines, from the corner in `r[N]`, and before them those of the other
    // side that negative angles reach.
    let mut r = [V::default(); 3 * 32 + 1];
    let along = &mut r[N..][..2 * N + 1];
    if vertical {
        along.copy_from_slice(&refs[2 * N..]);
    } else {
        for (r, &v) in along.iter_mut().zip(refs[..2 * N + 1].iter().rev()) {
            *r = v;
        }
    }
    let last = (N as i32 * angle) >> 5;
    if last < -1 {
        let inv = INV_ANGLE[usize::from(mode) - 11];
        for x in last..=-1 {
            let at = ((x * inv + 128) >> 8) as usize;
            let at = if vertical { 2 * N - at } else { 2 * N + at };
            r[(x + N as i32) as usize] = refs[at];
        }
    }
    predict_lines::<N, V>(&r, N, angle, !vertical, pred);
}

/// The lines of [`predict_angular`], columns of the block when `transposed`, from the samples along
/// them: `refs[base]` is the one before the first.
fn predict_lines<const N: usize, V: Sum>(
    refs: &[V],
    base: usize,
    angle: i32,
    transposed: bool,
    pred: &mut [V],
) {
    let pred = &mut pred.as_chunks_mut::<N>().0[..N];
    for (step, line) in (1..).zip(pred.iter_mut()) {
        let step = step * angle;
        let (index, fact) = (step >> 5, step & 31);
        let start = (base as i32 + index + 1) as usize;
        if fact == 0 {
            line.copy_from_slice(&refs[start..start + N]);
        } else {
            let near = &refs[start..start + N + 1];
            let (first, second, round) = (V::new(32 - fact), V::new(fact), V::new(16));
            for (x, o) in line.iter_mut().enumerate() {
                let sum = first.times(near[x]).plus(second.times(near[x + 1]));
                *o = sum.plus(round).shift(5);
            }
        }
    }
    if transposed {
        transpose(pred.first_chunk_mut().expect("N lines"));
    }
}

/// Swaps the rows and the columns of a block. Eight samples at a time is faster on x86-64 only.
fn transpose<const N: usize, V: Sum>(block: &mut [[V; N]; N]) {
    if N == 4 && size_of::<V>() == 2 {
        turn_square(
            block
                .as_flattened_mut()
                .first_chunk_mut()
                .expect("16 samples"),
        );
        return;
    }
    if N < 8 || !cfg!(target_arch = "x86_64") {
        for y in 0..N {
            for x in y + 1..N {
                (block[y][x], block[x][y]) = (block[x][y], block[y][x]);
            }
        }
        return;
    }
    let mut squares = [[[V::default(); 8]; 8]; 2];
    for y in (0..N).step_by(8) {
        for x in (y..N).step_by(8) {
            for ((y, x), square) in [(y, x), (x, y)].into_iter().zip(&mut squares) {
                let mut half = [[V::default(); 8]; 8];
                interleave(&block[y..y + 8], x, &mut half, 0);
                interleave(&half, 0, square, 0);
            }
            for ((y, x), square) in [(x, y), (y, x)].into_iter().zip(&squares) {
                interleave(square, 0, block[y..].first_chunk_mut().expect("8 rows"), x);
            }
        }
    }
}

/// Swaps the rows and the columns of a 4×4 block of samples of 16 bits, read and written by rows:
/// one sample at a time, the next read of a row would wait for the writes of its four samples.
#[inline(never)]
fn turn_square<V: Sum>(block: &mut [V; 16]) {
    let rows = block.as_chunks_mut::<4>().0;
    let row = |i: usize| (0..4).fold(0, |row, x| row | (rows[i][x].int() as u64) << (16 * x));
    let columns = turn(std::array::from_fn(row));
    for (row, column) in rows.iter_mut().zip(columns) {
        *row = std::array::from_fn(|x| V::new((column >> (16 * x)) as i32));
    }
}

/// The columns of four rows of four samples of 16 bits.
#[inline(always)]
fn turn(rows: [u64; 4]) -> [u64; 4] {
    const EVEN: u64 = 0x0000_ffff_0000_ffff;
    const LOW: u64 = 0xffff_ffff;
    let pair = |a: u64, b: u64| (a & EVEN | (b & EVEN) << 16, a >> 16 & EVEN | b & !EVEN);
    let ((a, b), (c, d)) = (pair(rows[0], rows[1]), pair(rows[2], rows[3]));
    [
        a & LOW | c << 32,
        b & LOW | d << 32,
        a >> 32 | c & !LOW,
        b >> 32 | d & !LOW,
    ]
}

/// Intra prediction of the 4×4 block at (`x0`, `y0`) of a plane, from the samples next to it: its
/// rows, of four samples of 16 bits. With `edges`, the largest sample, the modes 1, 10 and 26 smooth
/// the first line and column. Most blocks of detailed photos are like this: everything stays in
/// registers, for samples of at most 10 bits.
#[inline]
fn predict_square<T: PlaneSample>(
    plane: &[T],
    stride: usize,
    (x0, y0): (usize, usize),
    (has_right, has_below): (bool, bool),
    mode: u8,
    edges: Option<i32>,
) -> [u64; 4] {
    const ONES: u64 = 0x0001_0001_0001_0001;
    let above = &plane[(y0 - 1) * stride + x0 - 1..][..9];
    let four = |first: usize| T::lanes(above[first..].first_chunk().expect("4 of 9 samples"));
    let column = &plane[y0 * stride + x0 - 1..];
    let left = |y: usize| column[y * stride].to_i32() as u64;
    let lefts = |rows: [usize; 4]| {
        let rows = rows.into_iter().rev();
        rows.fold(0, |lanes, y| lanes << 16 | left(y))
    };
    let after = |lanes: u64, there: bool, next: &dyn Fn() -> u64| {
        if there { next() } else { (lanes >> 48) * ONES }
    };
    if mode == 0 {
        let top = four(1);
        let right = if has_right { above[5] } else { above[4] };
        let below = left(if has_below { 4 } else { 3 });
        let sides = right.to_i32() as u64 * 0x0004_0003_0002_0001 + 4 * ONES;
        return std::array::from_fn(|y| {
            let y1 = y as u64 + 1;
            let sum = sides + left(y) * 0x0000_0001_0002_0003 + top * (4 - y1) + below * y1 * ONES;
            sum >> 3 & (0x1fff * ONES)
        });
    }
    if matches!(mode, 1 | 10 | 26) {
        const FIRST: u64 = 0xffff;
        let (top, side) = (four(1), lefts([0, 1, 2, 3]));
        let first = |lanes: u64| lanes & FIRST;
        // The sample at one end, moved like those along the other side.
        let moved = |from: u64, max: i32| {
            let corner = above[0].to_i32();
            move |v: u64| (from as i32 + ((v as i32 - corner) >> 1)).clamp(0, max) as u64
        };
        if mode == 26 {
            let mut rows = [top; 4];
            if let Some(max) = edges {
                let moved = moved(first(top), max);
                for (y, row) in rows.iter_mut().enumerate() {
                    *row = top & !FIRST | moved(first(side >> (16 * y)));
                }
            }
            return rows;
        }
        if mode == 10 {
            let mut rows = std::array::from_fn(|y| first(side >> (16 * y)) * ONES);
            if let Some(max) = edges {
                let moved = moved(first(side), max);
                rows[0] = (0..4).fold(0, |row, x| row | moved(first(top >> (16 * x))) << (16 * x));
            }
            return rows;
        }
        // Each lane of the product sums some of the lanes: the last one, all of them.
        let dc = ((top + side).wrapping_mul(ONES) >> 48).wrapping_add(4) >> 3;
        let mut rows = [dc * ONES; 4];
        if edges.is_some() {
            let smooth = |lanes: u64| (lanes + (3 * dc + 2) * ONES) >> 2 & (0x3fff * ONES);
            let (above, left) = (smooth(top), smooth(side));
            rows[0] = above;
            for (y, row) in rows.iter_mut().enumerate() {
                *row = *row & !FIRST | first(left >> (16 * y));
            }
            let corner = (first(side) + 2 * dc + first(top) + 2) >> 2;
            rows[0] = rows[0] & !FIRST | corner;
        }
        return rows;
    }
    let (vertical, angle) = (mode >= 18, INTRA_PRED_ANGLE[usize::from(mode) - 2]);
    // The neighbours along the lines: the eight after the corner, or for negative angles three of the
    // other side, the corner and four.
    let near = if vertical {
        four(1)
    } else {
        lefts([0, 1, 2, 3])
    };
    let (low, high) = if angle >= 0 {
        let far = if vertical {
            after(near, has_right, &|| four(5))
        } else {
            after(near, has_below, &|| lefts([4, 5, 6, 7]))
        };
        (near, far)
    } else {
        let [a, b, c] = SQUARE_SIDES[usize::from(mode - 11) & 15];
        let other = |at: u8| {
            let at = usize::from(at);
            if vertical {
                left(at - 1)
            } else {
                above[at & 7].to_i32() as u64
            }
        };
        let corner = above[0].to_i32() as u64;
        let (a, b, c) = (other(a), other(b), other(c));
        (a | b << 16 | c << 32 | corner << 48, near)
    };
    let along = u128::from(low) | u128::from(high) << 64;
    let first = if angle < 0 { 4 } else { 0 };
    let lines = std::array::from_fn(|y| {
        let step = (y as i32 + 1) * angle;
        let (index, fact) = ((step >> 5) + first, (step & 31) as u64);
        let near = along >> ((16 * index as u32) & 127);
        let sum = (near as u64).wrapping_mul(32 - fact);
        let next = ((near >> 16) as u64).wrapping_mul(fact);
        sum.wrapping_add(next).wrapping_add(16 * ONES) >> 5 & (0x7ff * ONES)
    });
    if vertical { lines } else { turn(lines) }
}

/// Takes one sample of the first four rows and one of the last four in turn, from the columns
/// `x..x + 8` to the columns `to_x..to_x + 8`: three times is a transposition. Out of line, or
/// LLVM turns several in a row into moves of single samples. `rows`, eight of them, is a slice: LLVM
/// would read an array by eight samples from the middle of a row, which waits for the writes of two.
#[inline(never)]
fn interleave<const N: usize, const M: usize, V: Sum>(
    rows: &[[V; N]],
    x: usize,
    to: &mut [[V; M]; 8],
    to_x: usize,
) {
    let (first, last) = rows.split_at(4);
    let to = to.as_chunks_mut::<2>().0;
    for ((a, b), [low, high]) in first.iter().zip(last).zip(to) {
        let (a, b) = (&a[x..x + 8], &b[x..x + 8]);
        let (low, high) = (&mut low[to_x..to_x + 8], &mut high[to_x..to_x + 8]);
        for k in 0..4 {
            (low[2 * k], low[2 * k + 1]) = (a[k], b[k]);
            (high[2 * k], high[2 * k + 1]) = (a[4 + k], b[4 + k]);
        }
    }
}

/// The modes, as bits, further than `threshold` from the horizontal (10) and the vertical (26).
const fn smoothed(threshold: u8) -> u64 {
    let (mut modes, mut mode) = (1, 2);
    while mode < 35u8 {
        let far = mode.abs_diff(10) > threshold && mode.abs_diff(26) > threshold;
        modes |= (far as u64) << mode;
        mode += 1;
    }
    modes
}

/// The intra modes that copy neighbours along lines, DC (1), horizontal (10) and vertical (26), into
/// a block of `out`. With `edges`, the largest sample, the first line and column are smoothed.
fn copy_neighbours<V: Sum, O: Copy>(
    n: usize,
    mode: u8,
    refs: &[V],
    edges: Option<i32>,
    put: impl Fn(i32) -> O,
    out: &mut [O],
    stride: usize,
) {
    match n {
        4 => copy_neighbours_of::<4, V, O>(mode, refs, edges, put, out, stride),
        8 => copy_neighbours_of::<8, V, O>(mode, refs, edges, put, out, stride),
        16 => copy_neighbours_of::<16, V, O>(mode, refs, edges, put, out, stride),
        _ => copy_neighbours_of::<32, V, O>(mode, refs, edges, put, out, stride),
    }
}

#[inline(always)]
fn copy_neighbours_of<const N: usize, V: Sum, O: Copy>(
    mode: u8,
    refs: &[V],
    edges: Option<i32>,
    put: impl Fn(i32) -> O,
    out: &mut [O],
    stride: usize,
) {
    let (left, corner) = (&refs[..2 * N], refs[2 * N].int());
    let left = |y: usize| left[2 * N - 1 - y].int();
    let top: &[V; N] = refs[2 * N + 1..].first_chunk().expect("N neighbours");
    let sum = || (0..N).map(|i| top[i].int() + left(i)).sum::<i32>();
    let dc = if mode == 1 {
        (sum() + N as i32) >> (N.trailing_zeros() + 1)
    } else {
        0
    };
    let mut line = [put(dc); N];
    if mode == 26 {
        for x in 0..N {
            line[x] = put(top[x].int());
        }
    }
    for y in 0..N {
        if mode == 10 {
            line = [put(left(y)); N];
        }
        out[y * stride..][..N].copy_from_slice(&line);
    }
    let Some(max) = edges else { return };
    match mode {
        26 => {
            for y in 0..N {
                let v = top[0].int() + ((left(y) - corner) >> 1);
                out[y * stride] = put(v.clamp(0, max));
            }
        }
        10 => {
            for x in 0..N {
                let v = left(0) + ((top[x].int() - corner) >> 1);
                out[x] = put(v.clamp(0, max));
            }
        }
        _ => {
            for x in 0..N {
                out[x] = put((top[x].int() + 3 * dc + 2) >> 2);
            }
            for y in 1..N {
                out[y * stride] = put((left(y) + 3 * dc + 2) >> 2);
            }
            out[0] = put((left(0) + 2 * dc + top[0].int() + 2) >> 2);
        }
    }
}

/// The reference samples of an `N`×`N` block, from those next to it and, on each side, the `N` that
/// follow when they are there.
fn near_references<const N: usize, T: PlaneSample, V: Sum>(
    plane: &[T],
    stride: usize,
    (x0, y0): (usize, usize),
    (has_right, has_below): (bool, bool),
    needs: Neighbours,
    refs: &mut [V],
) {
    let refs = &mut refs[..4 * N + 1];
    let row = &plane[(y0 - 1) * stride + x0 - 1..][..2 * N + 1];
    let last = V::new(row[N].to_i32());
    let (near, far) = refs[2 * N..].split_at_mut(N + 1);
    for (r, v) in near.iter_mut().zip(row) {
        *r = V::new(v.to_i32());
    }
    // Chosen without a branch: it changes at each block.
    for (r, v) in far.iter_mut().zip(&row[N + 1..]) {
        *r = if has_right { V::new(v.to_i32()) } else { last };
    }
    if !needs.left {
        return;
    }
    let column = |first: usize, refs: &mut [V]| {
        let mut at = first * stride + x0 - 1;
        for r in refs[..N].iter_mut().rev() {
            *r = V::new(plane[at].to_i32());
            at += stride;
        }
    };
    let (far, near) = refs[..2 * N].split_at_mut(N);
    column(y0, near);
    if has_below {
        column(y0 + N, far);
    } else if needs.below {
        far.fill(near[0]);
    }
}

/// The samples of a prediction and of a residual. Out of line, LLVM reads whole vectors.
#[inline(never)]
fn add_square<T: PlaneSample>(pred: &[u16; 16], residual: &[[i16; 8]; 2], max: i32) -> [T; 16] {
    let residual = residual.as_flattened();
    std::array::from_fn(|i| T::from_sum(pred[i], residual[i].into(), max))
}

/// Writes an `n`×`n` prediction, plus its residual if any, at the start of `block`, whose rows are
/// `stride` samples apart.
fn store_block<T: PlaneSample, V: Sum, R: Residual>(
    n: usize,
    block: &mut [T],
    stride: usize,
    pred: &[V],
    residual: Option<&[R]>,
    max: i32,
) {
    match n {
        4 => store_block_of::<4, T, V, R>(block, stride, pred, residual, max),
        8 => store_block_of::<8, T, V, R>(block, stride, pred, residual, max),
        16 => store_block_of::<16, T, V, R>(block, stride, pred, residual, max),
        _ => store_block_of::<32, T, V, R>(block, stride, pred, residual, max),
    }
}

/// [`store_block`] for one size, which the compiler vectorizes.
fn store_block_of<const N: usize, T: PlaneSample, V: Sum, R: Residual>(
    block: &mut [T],
    stride: usize,
    pred: &[V],
    residual: Option<&[R]>,
    max: i32,
) {
    // `pred` may be a longer buffer. Rows by hand: an iterator of chunks divides by `stride`.
    let pred = &pred.as_chunks::<N>().0[..N];
    if let Some(residual) = residual {
        for (y, (p, r)) in pred.iter().zip(residual.as_chunks::<N>().0).enumerate() {
            let row = &mut block[y * stride..][..N];
            for x in 0..N {
                row[x] = p[x].add_residual(r[x].into(), max);
            }
        }
    } else {
        for (y, p) in pred.iter().enumerate() {
            let row = &mut block[y * stride..][..N];
            for x in 0..N {
                row[x] = T::from_in_range(p[x].int());
            }
        }
    }
}

/// Adds a residual to the `n`×`n` prediction at the start of `block`, whose rows are `stride`
/// samples apart.
fn add_block<T: PlaneSample>(n: usize, block: &mut [T], stride: usize, residual: &[i32], max: i32) {
    match n {
        4 => add_block_of::<4, T, _>(block, stride, residual, max),
        8 => add_block_of::<8, T, _>(block, stride, residual, max),
        16 => add_block_of::<16, T, _>(block, stride, residual, max),
        _ => add_block_of::<32, T, _>(block, stride, residual, max),
    }
}

/// [`add_block`] for one size, which the compiler vectorizes.
fn add_block_of<const N: usize, T: PlaneSample, R: Residual>(
    block: &mut [T],
    stride: usize,
    residual: &[R],
    max: i32,
) {
    for (y, r) in residual.as_chunks::<N>().0[..N].iter().enumerate() {
        let row = &mut block[y * stride..][..N];
        if max < 1 << 15 {
            for x in 0..N {
                row[x] = T::from_sum(row[x].to_i32() as u16, r[x].into(), max);
            }
        } else {
            for x in 0..N {
                row[x] = row[x].to_i32().add_residual(r[x].into(), max);
            }
        }
    }
}

/// Reference samples of an intra-predicted block, from
/// [`Reconstructor::intra_references`].
#[derive(Debug, Clone)]
pub struct IntraReferences {
    samples: [i32; 4 * 32 + 1],
    /// The filtered samples, for the modes that take them.
    smoothed: [i32; 4 * 32 + 1],
    c: usize,
    n: usize,
}

#[derive(Debug)]
enum RowFilters {
    U8(filters::FilteredRows<u8>),
    U16(filters::FilteredRows<u16>),
}

/// Takes rows of a picture, from the top down: a view of what it was not given yet, and how many
/// rows of that are ready. `false` stops the decoder.
pub type TakeRows<'t> = dyn FnMut(&DecodedFrameView<'_>, u32) -> bool + Send + Sync + 't;

/// See [`Reconstructor::give_rows`]. The wrapper keeps a [`Reconstructor`] unwind safe: after a
/// panic, nobody calls this again.
pub(crate) struct RowTaker<'t>(AssertUnwindSafe<Box<TakeRows<'t>>>);

impl<'t> RowTaker<'t> {
    pub(crate) fn new(take: &'t mut TakeRows<'_>) -> Self {
        Self(AssertUnwindSafe(Box::new(|view, rows| take(view, rows))))
    }
}

impl std::fmt::Debug for RowTaker<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RowTaker")
    }
}

/// Reconstructs a picture from the blocks emitted by the parser.
#[derive(Debug)]
pub struct Reconstructor<'a, F = Frame> {
    pub(crate) sps: &'a Sps,
    pub(crate) pps: &'a Pps,
    pub(crate) layout: CtbLayout,
    /// Whether the picture is a single tile: intra prediction then never crosses a tile.
    single_tile: bool,
    /// The picture being reconstructed (coded size, before cropping).
    pub frame: F,
    /// Mark of the slice that reconstructed each 4×4 luma block (0 = not yet).
    decoded: Vec<u8>,
    /// Whether the blocks before the current one, in decoding order, are those that intra
    /// prediction may read: `decoded` is then left alone.
    in_order: bool,
    w4: usize,
    slice_addr: u32,
    /// What the current slice writes in `decoded`.
    slice_mark: u8,
    slice_cb_qp_offset: i32,
    slice_cr_qp_offset: i32,
    /// `PpsActQpOffsetY + slice_act_y_qp_offset`, and the same for Cb and Cr.
    act_qp_offsets: [i32; 3],
    /// `tu_residual_act_flag` of the transform blocks that follow, and the residuals of their
    /// three planes, one after the other: they are changed together.
    act: bool,
    act_residual: Vec<i32>,
    /// Luma residual of the current transform unit, for cross-component prediction (4:4:4).
    luma_residual: Vec<i32>,
    /// Scratch buffers reused across transform blocks (prediction, residual, dequantized
    /// coefficients, and 2-D inverse transform intermediate column pass), 32×32 each.
    scratch: Vec<i32>,
    predicted: Vec<u16>,
    /// [`scaling_factors`] of the active scaling list; empty without one.
    factors: Vec<u8>,
    /// Information for the in-loop filters.
    pub(crate) filter_info: FilterInfo,
    /// `RefPicList0` and `RefPicList1` of the current slice: each picture and its POC.
    refs: [Vec<(Samples<'a>, i32, bool)>; 2],
    /// Explicit weighted prediction of the current slice, per entry of each list.
    weights: [Option<Vec<crate::slice::PredWeight>>; 2],
    /// Luma lines from `frame` to the picture whose row of CTBs it is, and the heights of that
    /// picture: those of its references.
    y_offset: i32,
    ref_heights: [u32; 3],
    /// Prediction buffers of inter blocks (two lists), reused across blocks.
    inter_scratch: InterScratch,
    /// How far the in-loop filters are, and their buffers.
    row_filters: RowFilters,
    /// The first line that each plane still holds, once [`give_rows`](Self::give_rows) dropped some.
    first: [usize; 3],
    /// Who takes the rows of the picture as soon as they are decoded, and those it has.
    rows: Option<RowTaker<'a>>,
    given: u32,
    /// Number of threads of the in-loop filters.
    pub(crate) threads: usize,
    /// Whether the in-loop filters were applied while decoding.
    pub(crate) filtered: bool,
    /// Whether the in-loop filters follow the rows of CTBs, on one thread.
    pub(crate) follow: bool,
    /// Whether the grids are those of this picture: see [`set_grids`](Self::set_grids).
    is_set: bool,
    /// Who else reads the picture while it is decoded.
    pub(crate) publisher: Option<Publisher<'a>>,
    /// The collocated picture, if it may still be decoded.
    pub(crate) collocated: Option<&'a RowsPicture>,
    /// Stops the in-loop filters, and the rows of CTBs decoded side by side.
    pub(crate) cancel: Cancel,
    /// Deferred error (the sink interface cannot return errors).
    pub error: Option<Error>,
}

/// The neighbours that an intra prediction reads: the samples on the left of the block, and those
/// that follow them below.
#[derive(Clone, Copy)]
struct Neighbours {
    left: bool,
    below: bool,
}

impl Neighbours {
    const ALL: Self = Self {
        left: true,
        below: true,
    };
}

/// The reference pictures of a slice, for the rows of CTBs decoded side by side.
pub(crate) struct References<'a> {
    lists: [Vec<(Samples<'a>, i32, bool)>; 2],
    weights: [Option<Vec<crate::slice::PredWeight>>; 2],
    heights: [u32; 3],
}

/// Predictions of inter blocks, in 16 bits or for samples of over 12 bits.
#[derive(Debug, Default)]
struct InterScratch {
    narrow: Vec<i16>,
    wide: Vec<i32>,
}

/// The samples of a reference picture.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Samples<'a> {
    /// The picture being decoded, before the in-loop filters.
    Current,
    Whole(&'a Frame),
    Narrow(&'a Frame8),
    /// A picture that may still be decoded, on another thread.
    Rows(&'a RowsPicture),
}

impl Samples<'_> {
    /// The size of its planes and its bit depths, unless it is the current picture.
    fn format(&self) -> Option<([u32; 3], [u32; 3], [u8; 2])> {
        match self {
            Self::Current => None,
            Self::Whole(frame) => Some((frame.widths, frame.heights, frame.bit_depth)),
            Self::Narrow(frame) => Some((frame.widths, frame.heights, frame.bit_depth)),
            Self::Rows(picture) => {
                let format = picture.spare.format();
                Some((format.widths, format.heights, format.bit_depth))
            }
        }
    }

    /// Predicts component `c` of a block, given in luma samples, from another picture.
    fn predict(
        &self,
        c: usize,
        block: (u32, u32, u32, u32),
        mv: inter::Mv,
        sub: (u32, u32),
        goal: impl inter::Goal,
    ) {
        let size =
            |widths: &[u32; 3], heights: &[u32; 3]| (widths[c] as usize, heights[c] as usize);
        let deep = usize::from(c > 0);
        match self {
            Self::Current => {}
            Self::Whole(frame) => {
                let (size, depth) = (size(&frame.widths, &frame.heights), frame.bit_depth[deep]);
                let plane = &&frame.planes[c][..];
                inter::predict_from_plane(plane, size, depth, c, block, mv, sub, goal);
            }
            Self::Narrow(frame) => {
                let size = size(&frame.widths, &frame.heights);
                let plane = &&frame.planes[c][..];
                inter::predict_from_plane(plane, size, 8, c, block, mv, sub, goal);
            }
            Self::Rows(picture) => {
                let format = picture.spare.format();
                let (size, depth) = (
                    size(&format.widths, &format.heights),
                    format.bit_depth[deep],
                );
                match picture.bands() {
                    AllBands::Narrow(bands) => {
                        let plane = &picture.plane(bands, c);
                        inter::predict_from_plane(plane, size, 8, c, block, mv, sub, goal);
                    }
                    AllBands::Wide(bands) => {
                        let plane = &picture.plane(bands, c);
                        inter::predict_from_plane(plane, size, depth, c, block, mv, sub, goal);
                    }
                }
            }
        }
    }
}

/// A reference picture and its explicit weights.
type UsedReference<'a> = (Samples<'a>, Option<&'a crate::slice::PredWeight>);

/// The explicit weights of component `c`, unless they change nothing.
fn explicit_weights(used: &[Option<UsedReference<'_>>; 2], c: usize) -> [Option<inter::Weight>; 2] {
    let weights = used.map(|used| {
        used.and_then(|(_, w)| w).map(|w| inter::Weight {
            weight: w.weight[c],
            offset: w.offset[c],
            log2_denom: w.log2_denom[usize::from(c > 0)],
        })
    });
    let neutral = |w: &inter::Weight| w.weight == 1 << w.log2_denom && w.offset == 0;
    if weights.iter().flatten().all(neutral) {
        [None; 2]
    } else {
        weights
    }
}

/// Reusable backing storage for [`Reconstructor`], avoiding allocations across repeated decodes.
#[derive(Debug, Default)]
pub struct ReconstructorBuffers {
    pub(crate) frame: Frame,
    decoded: Vec<u8>,
    luma_residual: Vec<i32>,
    scratch: Vec<i32>,
    predicted: Vec<u16>,
    factors: Vec<u8>,
    pub(crate) filter_info: FilterInfo,
    inter_scratch: InterScratch,
    pub(crate) sao_scratch: Vec<u16>,
}

/// Lines that leave the planes at once: moving those that stay costs time, and those that wait take
/// memory.
const ROWS: u32 = if cfg!(any(test, fuzzing)) { 8 } else { 128 };

/// The deblocking filter's state of an area, saved by [`Reconstructor::save_filter_state`].
#[derive(Debug, Clone, Default)]
pub struct FilterState {
    marks: Vec<u8>,
    motion: Vec<EdgeMotion>,
    qp_y: Vec<i8>,
    no_filter: Vec<bool>,
}

/// The caller, or whoever decodes the first block, calls [`Reconstructor::set_grids`], and
/// [`Reconstructor::grow`] before each row of CTBs.
fn init_reconstructor<'a, F: ReconFrame>(
    sps: &'a Sps,
    pps: &'a Pps,
    mut frame: F,
    row_filters: RowFilters,
    mut buf: ReconstructorBuffers,
    rows: Option<RowTaker<'a>>,
    whole: bool,
) -> Reconstructor<'a, F> {
    let w4 = sps.pic_width_in_luma_samples.div_ceil(4) as usize;
    let layout = CtbLayout::new(sps, pps);
    frame.reset(sps, whole);
    buf.filter_info.start(sps);
    buf.luma_residual.clear();
    buf.luma_residual.resize(32 * 32, 0);
    buf.scratch.clear();
    buf.scratch.resize(3 * 32 * 32 + PREDICTED, 0);
    buf.predicted.clear();
    buf.predicted.resize(PREDICTED, 0);
    // The lists of the PPS only replace those of an SPS that turns scaling on.
    match (sps.scaling_list.as_ref()).map(|list| pps.scaling_list.as_ref().unwrap_or(list)) {
        Some(list) => scaling_factors(list, &mut buf.factors),
        None => buf.factors.clear(),
    }
    Reconstructor {
        sps,
        pps,
        y_offset: 0,
        ref_heights: *frame.heights(),
        filter_info: buf.filter_info,
        single_tile: layout.col_bd.len() == 2 && layout.row_bd.len() == 2,
        layout,
        frame,
        decoded: buf.decoded,
        in_order: false,
        w4,
        slice_addr: 0,
        slice_mark: 1,
        slice_cb_qp_offset: 0,
        slice_cr_qp_offset: 0,
        act_qp_offsets: [0; 3],
        act: false,
        act_residual: Vec::new(),
        luma_residual: buf.luma_residual,
        scratch: buf.scratch,
        predicted: buf.predicted,
        factors: buf.factors,
        refs: [Vec::new(), Vec::new()],
        weights: [None, None],
        inter_scratch: buf.inter_scratch,
        row_filters,
        first: [0; 3],
        rows,
        given: 0,
        threads: 1,
        filtered: false,
        follow: false,
        is_set: false,
        publisher: None,
        collocated: None,
        cancel: Cancel::default(),
        error: None,
    }
}

impl<'a> Reconstructor<'a, Frame> {
    /// Creates a reconstructor for a picture.
    pub fn new(sps: &'a Sps, pps: &'a Pps) -> Self {
        Self::from_buffers(sps, pps, ReconstructorBuffers::default())
    }

    /// Creates a reconstructor for a picture, reusing heap allocations from `buf`.
    pub fn from_buffers(sps: &'a Sps, pps: &'a Pps, buf: ReconstructorBuffers) -> Self {
        let mut recon = Self::from_unset(sps, pps, buf, None, true);
        // An encoder codes areas several times.
        recon.in_order = false;
        recon.set_grids();
        recon.grow(u32::MAX);
        recon
    }

    /// Like [`from_buffers`](Self::from_buffers), before [`set_grids`](Self::set_grids).
    pub(crate) fn from_unset(
        sps: &'a Sps,
        pps: &'a Pps,
        mut buf: ReconstructorBuffers,
        rows: Option<RowTaker<'a>>,
        whole: bool,
    ) -> Self {
        let frame = std::mem::take(&mut buf.frame);
        let mut sao_scratch = std::mem::take(&mut buf.sao_scratch);
        sao_scratch.clear();
        let filters = RowFilters::U16(filters::FilteredRows::with(sao_scratch));
        let mut recon = init_reconstructor(sps, pps, frame, filters, buf, rows, whole);
        recon.set_in_order();
        recon
    }

    /// Like [`finish`](Self::finish), also returning the motion of every 4×4 luma block, for
    /// the pictures that use this one as collocated picture.
    pub fn finish_with_motion(self, skip_filters: bool, poc: i32) -> (Frame, inter::MotionField) {
        let buf = self.finish_into_buffers(skip_filters);
        (buf.frame, buf.filter_info.into_motion(poc))
    }

    /// Applies the in-loop filters (unless `skip_filters`) and returns the decoded picture,
    /// uncropped (see [`Frame::cropped`]).
    pub fn finish(self, skip_filters: bool) -> Frame {
        self.finish_into_buffers(skip_filters).frame
    }

    /// Applies the in-loop filters (unless `skip_filters`) and returns all internal buffers
    /// (including `frame`) so callers can reuse their heap allocations across pictures.
    pub fn finish_into_buffers(mut self, skip_filters: bool) -> ReconstructorBuffers {
        let mut rows =
            match std::mem::replace(&mut self.row_filters, RowFilters::U16(Default::default())) {
                RowFilters::U16(v) => v,
                RowFilters::U8(_) => Default::default(),
            };
        if !skip_filters && !self.filtered {
            let (widths, heights) = (self.frame.widths, self.frame.heights);
            let mut planes = std::mem::take(&mut self.frame.planes);
            if self.follow {
                rows.advance(
                    &mut planes,
                    self.first,
                    widths,
                    heights,
                    self.filter_context(),
                    u32::MAX,
                );
            } else {
                filters::deblock(&mut planes, widths, self.filter_context(), Edges::All);
                filters::sao(
                    &mut planes,
                    widths,
                    heights,
                    self.filter_context(),
                    &mut rows.scratch,
                );
            }
            self.frame.planes = planes;
        }
        self.publish_the_rest();
        ReconstructorBuffers {
            frame: self.frame,
            decoded: self.decoded,
            luma_residual: self.luma_residual,
            scratch: self.scratch,
            predicted: self.predicted,
            factors: self.factors,
            filter_info: self.filter_info,
            inter_scratch: self.inter_scratch,
            sao_scratch: rows.scratch,
        }
    }

    /// Sets the number of threads of the in-loop filters, 1 at first. The picture does not depend
    /// on it.
    pub fn set_threads(&mut self, threads: usize) {
        self.threads = threads;
    }

    /// The deblocked picture, leaving this one as it is: for encoders that choose SAO parameters
    /// on it.
    pub fn deblocked(&self) -> Frame {
        let mut frame = self.frame.clone();
        filters::deblock(
            &mut frame.planes,
            frame.widths,
            self.filter_context(),
            Edges::All,
        );
        frame
    }

    /// Intra prediction of an `n`×`n` block of component `c` at (`x0`, `y0`) (in samples of
    /// that component) with `mode`, from the samples reconstructed so far, into `pred`
    /// (row-major). Nothing is written to the picture: for encoders comparing modes.
    pub fn predict_block(&self, c: usize, x0: u32, y0: u32, n: usize, mode: u8, pred: &mut [i32]) {
        self.predict(c, x0, y0, n, mode, false, pred);
    }

    /// The reference samples of the intra prediction of a block (see
    /// [`predict_block`](Self::predict_block)), to predict it with several modes at once with
    /// [`predict_from`](Self::predict_from).
    pub fn intra_references(&self, c: usize, x0: u32, y0: u32, n: usize) -> IntraReferences {
        let mut refs = IntraReferences {
            samples: [0; 4 * 32 + 1],
            smoothed: [0; 4 * 32 + 1],
            c,
            n,
        };
        self.update_references(&mut refs, c, x0, y0, n);
        refs
    }

    /// Like [`intra_references`](Self::intra_references), into `refs`: spares its copies.
    pub fn update_references(
        &self,
        refs: &mut IntraReferences,
        c: usize,
        x0: u32,
        y0: u32,
        n: usize,
    ) {
        (refs.c, refs.n) = (c, n);
        self.reference_samples_into(c, x0, y0, n, Neighbours::ALL, &mut refs.samples);
        if n != 4 && self.smooths_references(c) {
            self.smooth_references(c, n, &refs.samples, &mut refs.smoothed);
        }
    }

    /// Intra prediction with `mode` from reference samples given by
    /// [`intra_references`](Self::intra_references), into `pred` (row-major).
    pub fn predict_from(&self, refs: &IntraReferences, mode: u8, pred: &mut [i32]) {
        let samples = if self.takes_smoothed(refs.c, refs.n, mode) {
            &refs.smoothed
        } else {
            &refs.samples
        };
        self.predict_mode(refs.c, refs.n, mode, false, samples, pred);
    }

    /// Like [`Sink::transform_block`], with the intra prediction of the block already
    /// computed (by [`predict_block`](Self::predict_block) or
    /// [`predict_from`](Self::predict_from)): for encoders, which predict before coding.
    pub fn reconstruct(&mut self, tb: &TransformBlock<'_>, prediction: &[i32]) {
        if self.error.is_none() {
            self.transform_block_impl(tb, Some(prediction));
        }
    }
}

impl<'a> Reconstructor<'a, Frame8> {
    /// Like [`from_unset`](Self::from_unset), for 8-bit samples.
    pub(crate) fn from_unset_8(
        sps: &'a Sps,
        pps: &'a Pps,
        frame8: Frame8,
        mut sao_scratch8: Vec<u8>,
        buf: ReconstructorBuffers,
        rows: Option<RowTaker<'a>>,
        whole: bool,
    ) -> Self {
        sao_scratch8.clear();
        let filters = RowFilters::U8(filters::FilteredRows::with(sao_scratch8));
        let mut recon = init_reconstructor(sps, pps, frame8, filters, buf, rows, whole);
        recon.set_in_order();
        recon
    }

    pub(crate) fn finish_into_buffers_8(
        mut self,
        skip_filters: bool,
        orig_frame: Frame,
        orig_sao: Vec<u16>,
    ) -> (Frame8, Vec<u8>, ReconstructorBuffers) {
        let mut rows =
            match std::mem::replace(&mut self.row_filters, RowFilters::U8(Default::default())) {
                RowFilters::U8(v) => v,
                RowFilters::U16(_) => Default::default(),
            };
        if !skip_filters && !self.filtered {
            let (widths, heights) = (self.frame.widths, self.frame.heights);
            let mut planes = std::mem::take(&mut self.frame.planes);
            if self.follow {
                rows.advance(
                    &mut planes,
                    self.first,
                    widths,
                    heights,
                    self.filter_context(),
                    u32::MAX,
                );
            } else {
                filters::deblock(&mut planes, widths, self.filter_context(), Edges::All);
                filters::sao(
                    &mut planes,
                    widths,
                    heights,
                    self.filter_context(),
                    &mut rows.scratch,
                );
            }
            self.frame.planes = planes;
        }
        self.publish_the_rest();
        let buf = ReconstructorBuffers {
            frame: orig_frame,
            decoded: self.decoded,
            luma_residual: self.luma_residual,
            scratch: self.scratch,
            predicted: self.predicted,
            factors: self.factors,
            filter_info: self.filter_info,
            inter_scratch: self.inter_scratch,
            sao_scratch: orig_sao,
        };
        (self.frame, rows.scratch, buf)
    }
}

// Only crate-private methods live in this impl block.
#[allow(private_bounds)]
impl<'a, F: ReconFrame> Reconstructor<'a, F> {
    /// Waits for the motion that the blocks of the row of CTBs `ctb_y` are predicted from, which is that
    /// of the same row: called where each row starts, and each slice.
    pub(crate) fn wait_for_collocated(&mut self, ctb_y: u32) {
        let place = self.publisher.as_ref().map(|p| p.place);
        if let Some(picture) = self.collocated
            && let Err(e) = picture.wait_for_motion((ctb_y + 1) * self.sps.ctb_size(), place)
        {
            self.error.get_or_insert(e);
        }
    }

    /// Gives the lines to `publisher` as soon as they are finished.
    pub(crate) fn publish(&mut self, publisher: Publisher<'a>) {
        self.publisher = Some(publisher);
        match &mut self.row_filters {
            RowFilters::U8(rows) => rows.soon = true,
            RowFilters::U16(rows) => rows.soon = true,
        }
    }

    /// Without scratch for the in-loop filters: for one row of CTBs of a wavefront, filtered later
    /// with the others.
    pub(crate) fn unfiltered(
        sps: &'a Sps,
        pps: &'a Pps,
        frame: F,
        buf: ReconstructorBuffers,
    ) -> Self {
        let mut recon = init_reconstructor(
            sps,
            pps,
            frame,
            RowFilters::U8(Default::default()),
            buf,
            None,
            true,
        );
        recon.set_grids();
        recon.grow(u32::MAX);
        recon
    }

    /// Decodes a row of CTBs of `picture`, `y_offset` luma lines below this one: its blocks refer
    /// to the same pictures.
    pub(crate) fn set_row_of<'r: 'a>(&mut self, picture: &References<'r>, y_offset: i32) {
        self.refs = picture.lists.clone();
        self.weights = picture.weights.clone();
        self.ref_heights = picture.heights;
        self.y_offset = y_offset;
    }

    /// The reference pictures of the current slice.
    pub(crate) fn references(&self) -> References<'a> {
        References {
            lists: self.refs.clone(),
            weights: self.weights.clone(),
            heights: self.ref_heights,
        }
    }

    /// Makes the planes hold the first `lines` luma lines. New memory is written once here and once
    /// by the blocks: row after row, it is still in the cache the second time.
    pub(crate) fn grow(&mut self, lines: u32) {
        let (widths, heights) = (*self.frame.widths(), *self.frame.heights());
        let (bit_depth, sh) = (*self.frame.bit_depth(), self.sps.chroma_subsampling().1);
        for (c, plane) in self.frame.planes_mut().iter_mut().enumerate() {
            let lines = if c == 0 { lines } else { lines.div_ceil(sh) };
            let len = widths[c] as usize * (lines.min(heights[c]) as usize - self.first[c]);
            if plane.len() < len {
                plane.resize(len, F::Sample::mid(bit_depth[usize::from(c > 0)]));
            }
        }
    }

    /// Sets the threads of a picture to decode, `max_threads` at most. The in-loop filters, applied
    /// if `filter`, follow the rows of CTBs when there is only one, unless blocks may be copied from
    /// the same picture: that is from samples not filtered.
    pub(crate) fn set_decoding_threads(&mut self, max_threads: usize, filter: bool) {
        self.threads = picture_threads(self.sps, max_threads);
        let own_reference = self.pps.scc_extension.curr_pic_ref_enabled_flag;
        self.follow = filter && self.threads <= 1 && !own_reference;
    }

    /// Filters what can be once the row of CTBs `ctb_y` is decoded, and gives it to those that wait.
    fn publish_row(&mut self, ctb_y: u32, rows: &mut filters::FilteredRows<F::Sample>) {
        // The picture will be refused. Blocks left out hold what the memory had before: samples of
        // another picture, maybe of more bits than the filters take.
        if self.error.is_some() {
            return;
        }
        if let Some(publisher) = &mut self.publisher {
            let decoded = (ctb_y + 1) * self.sps.ctb_size();
            publisher.motion(decoded, &self.filter_info);
        }
        self.follow(ctb_y, rows);
        if let Some(publisher) = &mut self.publisher {
            publisher.lines(self.frame.planes_mut(), self.first, rows.lines());
            let (first, decoded) = (publisher.first_lines(), (ctb_y + 1) * self.sps.ctb_size());
            if first[0] >= self.first[0] as u32 + ROWS && decoded < self.frame.heights()[0] {
                self.keep_from(first, decoded);
                let info = &mut self.filter_info;
                info.keep_motion_from((first[0] as usize >> 2) * info.w4);
            }
        }
    }

    /// Gives all of the picture, once it is finished.
    fn publish_the_rest(&mut self) {
        if let Some(publisher) = &mut self.publisher
            && !self.cancel.is_raised()
        {
            let heights = *self.frame.heights();
            publisher.motion(u32::MAX, &self.filter_info);
            publisher.lines(self.frame.planes_mut(), self.first, heights);
        }
    }

    /// Filters what can be once the row of CTBs `ctb_y` is decoded.
    fn follow(&mut self, ctb_y: u32, rows: &mut filters::FilteredRows<F::Sample>) {
        let (widths, heights) = (*self.frame.widths(), *self.frame.heights());
        let mut planes = std::mem::take(self.frame.planes_mut());
        let decoded = (ctb_y + 1) * self.sps.ctb_size();
        let first = self.first;
        rows.advance(
            &mut planes,
            first,
            widths,
            heights,
            self.filter_context(),
            decoded,
        );
        *self.frame.planes_mut() = planes;
        self.give_rows(rows.lines(), decoded);
    }

    /// What is left to show of the picture, in its planes: all of it, but for the rows given.
    pub(crate) fn window(&self) -> CropWindow {
        let mut window =
            CropWindow::from_sps(*self.frame.widths(), *self.frame.heights(), self.sps);
        for c in 0..3 {
            let given = if c == 0 {
                self.given
            } else {
                self.given / self.sps.chroma_subsampling().1
            };
            window.heights[c] = window.heights[c].saturating_sub(given);
            window.y[c] = (window.y[c] + given).saturating_sub(self.first[c] as u32);
        }
        window
    }

    /// Gives the rows that no filter changes any more, the first `lines` of each plane, and makes
    /// room for others in their place, once `decoded` luma lines are.
    fn give_rows(&mut self, lines: [u32; 3], decoded: u32) {
        if self.rows.is_none() || self.error.is_some() || self.cancel.is_raised() {
            return;
        }
        let (widths, heights) = (*self.frame.widths(), *self.frame.heights());
        let whole = CropWindow::from_sps(widths, heights, self.sps);
        let sh = self.sps.chroma_subsampling().1;
        let mut end = lines[0].saturating_sub(whole.y[0]);
        if whole.heights[1] > 0 {
            // Colours in between two lines of chroma come from both.
            let chroma = lines[1].min(lines[2]).saturating_sub(whole.y[1] + 1);
            end = end.min(chroma * sh);
        }
        let end = end.min(whole.heights[0]) / sh * sh;
        if end < self.given + ROWS {
            return;
        }
        let window = self.window();
        if let Some(RowTaker(take)) = &mut self.rows
            && !(take.0)(&self.frame.view(window), end - self.given)
        {
            self.error = Some(Error::Cancelled);
        }
        self.given = end;
        self.keep_from(
            [0, 1, 2].map(|c| whole.y[c] + if c == 0 { end } else { end / sh }),
            decoded,
        );
    }

    /// Makes room for other lines in the place of those before the `first` of each plane, once
    /// `decoded` luma lines are there.
    fn keep_from(&mut self, first: [u32; 3], decoded: u32) {
        let (widths, heights) = (*self.frame.widths(), *self.frame.heights());
        let sh = self.sps.chroma_subsampling().1;
        for (c, plane) in self.frame.planes_mut().iter_mut().enumerate() {
            if widths[c] > 0 {
                let sh = if c == 0 { 1 } else { sh };
                let first = first[c] as usize;
                let last = (decoded / sh).min(heights[c]) as usize;
                let [start, end] = [first, last].map(|y| (y - self.first[c]) * widths[c] as usize);
                plane.copy_within(start..end, 0);
                self.first[c] = first;
            }
        }
    }

    /// Applies the deblocking filter to `edges` of the picture.
    pub(crate) fn deblock(&mut self, edges: Edges) {
        let widths = *self.frame.widths();
        let mut planes = std::mem::take(self.frame.planes_mut());
        filters::deblock(&mut planes, widths, self.filter_context(), edges);
        *self.frame.planes_mut() = planes;
    }

    /// The picture without in-loop filters, and the buffers.
    pub(crate) fn into_unfiltered(self) -> (F, ReconstructorBuffers) {
        let buffers = ReconstructorBuffers {
            frame: Frame::default(),
            decoded: self.decoded,
            luma_residual: self.luma_residual,
            scratch: self.scratch,
            predicted: self.predicted,
            factors: self.factors,
            filter_info: self.filter_info,
            inter_scratch: self.inter_scratch,
            sao_scratch: Vec::new(),
        };
        (self.frame, buffers)
    }

    /// Puts the samples `line` of component `c` in the last line of the first row of CTBs, from
    /// sample `x` on, and marks the luma blocks there as reconstructed.
    pub(crate) fn import_above(&mut self, c: usize, x: usize, line: &[F::Sample]) {
        let size = self.sps.ctb_size();
        let sh = if c == 0 {
            1
        } else {
            self.sps.chroma_subsampling().1
        };
        let start = ((size / sh) as usize - 1) * self.frame.widths()[c] as usize + x;
        self.frame.plane_mut(c)[start..start + line.len()].copy_from_slice(line);
        if c == 0 {
            self.mark_decoded(x as u32, size - 4, line.len() as u32, 4);
        }
    }
}

impl<'a, F> Reconstructor<'a, F> {
    /// The blocks of the first slice will come in decoding order, from the top left corner.
    pub(crate) fn set_in_order(&mut self) {
        self.in_order = self.single_tile && !self.pps.constrained_intra_pred_flag;
    }

    /// Clears and sizes the grids that the blocks fill, once, before the first of them. A
    /// wavefront has its own grids.
    pub(crate) fn set_grids(&mut self) {
        if !self.is_set {
            let ctbs = (self.layout.width * self.layout.height) as usize;
            self.filter_info.reset_grids(ctbs);
            let units = self.filter_info.w4 * self.filter_info.h4;
            reset_grid(&mut self.decoded, if self.in_order { 0 } else { units });
            self.is_set = true;
        }
    }

    pub(crate) fn filter_context(&self) -> FilterContext<'_> {
        FilterContext {
            info: &self.filter_info,
            sps: self.sps,
            pps: self.pps,
            layout: &self.layout,
            threads: self.threads,
            cancel: &self.cancel,
        }
    }

    /// Must be called before the blocks of each slice segment.
    pub fn start_slice(&mut self, header: &crate::slice::SliceHeader) {
        if !header.dependent_slice_segment_flag {
            // An encoder may start the same slice again.
            if self.slice_addr != header.slice_segment_address {
                self.slice_addr = header.slice_segment_address;
                if std::mem::take(&mut self.in_order) {
                    reset_grid(&mut self.decoded, self.w4 * self.filter_info.h4);
                }
                next_mark(&mut self.slice_mark, &mut self.decoded);
            }
        }
        self.slice_cb_qp_offset = i32::from(header.slice_cb_qp_offset);
        self.slice_cr_qp_offset = i32::from(header.slice_cr_qp_offset);
        self.act_qp_offsets = header.act_qp_offsets.map(i32::from);
        // A dependent segment goes on with the slice before it, and has the same parameters: a new
        // entry would make its start a slice border for the filters.
        if !header.dependent_slice_segment_flag || self.filter_info.slices.is_empty() {
            // Blocks keep the index of their slice on 16 bits.
            if self.filter_info.slices.len() > usize::from(u16::MAX) {
                let error = Error::Unimplemented("more than 65536 slices in a picture");
                self.error.get_or_insert(error);
                return;
            }
            self.filter_info.slices.push(SliceFilterParams {
                deblocking_disabled: header.slice_deblocking_filter_disabled_flag,
                beta_offset_div2: header.slice_beta_offset_div2,
                tc_offset_div2: header.slice_tc_offset_div2,
                loop_filter_across_slices: header.slice_loop_filter_across_slices_enabled_flag,
            });
        }
    }

    /// Sets `RefPicList0` and `RefPicList1` of the slice whose blocks follow: the reference
    /// pictures, already filtered, with their POC and whether they are long-term pictures,
    /// and the explicit prediction weights of
    /// each list, if any. `RefPicList1` is empty for P slices. `None` is the picture being
    /// decoded, before the in-loop filters.
    pub fn set_references(
        &mut self,
        lists: [Vec<(Option<&'a Frame>, i32, bool)>; 2],
        weights: [Option<Vec<crate::slice::PredWeight>>; 2],
    ) {
        let samples = |frame: Option<_>| frame.map_or(Samples::Current, Samples::Whole);
        let lists = lists.map(|list| {
            let list = list.into_iter();
            list.map(|(frame, poc, lt)| (samples(frame), poc, lt))
                .collect()
        });
        self.set_reference_samples(lists, weights);
    }

    /// [`set_references`](Self::set_references) from pictures of any kind.
    pub(crate) fn set_reference_samples(
        &mut self,
        lists: [Vec<(Samples<'a>, i32, bool)>; 2],
        weights: [Option<Vec<crate::slice::PredWeight>>; 2],
    ) {
        self.refs = lists;
        self.weights = weights;
    }

    /// Appends the block edge flags of a luma area to `out`, row by row of 4×4 units, to put
    /// them back with [`restore_edges`](Self::restore_edges): for encoders that try several
    /// codings of the same area.
    pub fn save_edges(&self, x: u32, y: u32, w: u32, h: u32, out: &mut Vec<u8>) {
        let info = &self.filter_info;
        let (x0, x1) = (x as usize >> 2, ((x + w) as usize).div_ceil(4).min(info.w4));
        for yy in (y as usize >> 2)..((y + h) as usize).div_ceil(4).min(info.h4) {
            out.extend_from_slice(&info.marks[yy * info.w4 + x0..yy * info.w4 + x1]);
        }
    }

    /// Puts back edge flags saved by [`save_edges`](Self::save_edges) for the same area.
    pub fn restore_edges(&mut self, x: u32, y: u32, w: u32, h: u32, saved: &[u8]) {
        let info = &mut self.filter_info;
        let (x0, x1) = (x as usize >> 2, ((x + w) as usize).div_ceil(4).min(info.w4));
        let mut k = 0;
        for yy in (y as usize >> 2)..((y + h) as usize).div_ceil(4).min(info.h4) {
            let row = &mut info.marks[yy * info.w4 + x0..yy * info.w4 + x1];
            for (marks, saved) in row.iter_mut().zip(&saved[k..]) {
                *marks = *marks & (INTER | CODED) | saved & !(INTER | CODED);
            }
            k += row.len();
        }
    }

    /// Saves what the deblocking filter knows of a luma area: edge flags, intra and coded
    /// flags and motion of each 4×4 block. For encoders that try inter and intra codings of
    /// the same area, with [`restore_filter_state`](Self::restore_filter_state).
    pub fn save_filter_state(&self, x: u32, y: u32, w: u32, h: u32) -> FilterState {
        let info = &self.filter_info;
        let (x0, x1) = (x as usize >> 2, ((x + w) as usize).div_ceil(4).min(info.w4));
        let mut state = FilterState::default();
        for yy in (y as usize >> 2)..((y + h) as usize).div_ceil(4).min(info.h4) {
            let r = yy * info.w4 + x0..yy * info.w4 + x1;
            let len = r.len();
            state.marks.extend_from_slice(&info.marks[r.clone()]);
            state.qp_y.extend_from_slice(&info.qp_y[r.clone()]);
            state
                .no_filter
                .extend_from_slice(&info.no_filter[r.clone()]);
            // Rows without any inter block yet may not be there.
            match info.motion.get(r) {
                Some(motion) => state.motion.extend_from_slice(motion),
                None => state
                    .motion
                    .resize(state.motion.len() + len, EdgeMotion::default()),
            }
        }
        state
    }

    /// Puts back a state saved by [`save_filter_state`](Self::save_filter_state) for the same
    /// area.
    pub fn restore_filter_state(&mut self, x: u32, y: u32, w: u32, h: u32, state: &FilterState) {
        let info = &mut self.filter_info;
        info.motion.resize(info.w4 * info.h4, EdgeMotion::default());
        let (x0, x1) = (x as usize >> 2, ((x + w) as usize).div_ceil(4).min(info.w4));
        let mut k = 0;
        for yy in (y as usize >> 2)..((y + h) as usize).div_ceil(4).min(info.h4) {
            let r = yy * info.w4 + x0..yy * info.w4 + x1;
            let n = r.len();
            info.marks[r.clone()].copy_from_slice(&state.marks[k..k + n]);
            info.motion[r].copy_from_slice(&state.motion[k..k + n]);
            k += n;
        }
    }

    /// Puts back a whole state saved by [`save_filter_state`](Self::save_filter_state), with
    /// the `QpY` and bypass flags of its blocks: for an encoder coding a picture's CTUs in
    /// several reconstructors, to gather them in one before filtering.
    pub fn import_filter_state(&mut self, x: u32, y: u32, w: u32, h: u32, state: &FilterState) {
        self.restore_filter_state(x, y, w, h, state);
        let info = &mut self.filter_info;
        let (x0, x1) = (x as usize >> 2, ((x + w) as usize).div_ceil(4).min(info.w4));
        let mut k = 0;
        for yy in (y as usize >> 2)..((y + h) as usize).div_ceil(4).min(info.h4) {
            let r = yy * info.w4 + x0..yy * info.w4 + x1;
            let n = r.len();
            info.qp_y[r.clone()].copy_from_slice(&state.qp_y[k..k + n]);
            info.no_filter[r].copy_from_slice(&state.no_filter[k..k + n]);
            k += n;
        }
    }

    /// Marks block edges (left and top) for the deblocking filter.
    fn mark_edges(&mut self, x: u32, y: u32, w: u32, h: u32) {
        let info = &mut self.filter_info;
        let (x4, y4) = (x as usize >> 2, y as usize >> 2);
        for yy in y4..((y + h) as usize).div_ceil(4).min(info.h4) {
            info.marks[yy * info.w4 + x4] |= 1;
        }
        for xx in x4..((x + w) as usize).div_ceil(4).min(info.w4) {
            info.marks[y4 * info.w4 + xx] |= 2;
        }
    }

    /// Marks a luma area as reconstructed or not, which decides whether intra prediction may
    /// use its samples. For encoders that try several codings of the same area: before trying
    /// again, the area must be marked as not reconstructed.
    pub fn set_reconstructed(&mut self, x: u32, y: u32, w: u32, h: u32, reconstructed: bool) {
        if reconstructed {
            self.mark_decoded(x, y, w, h);
        } else {
            let h4 = self.decoded.len() / self.w4;
            for yy in (y as usize >> 2)..((y + h) as usize).div_ceil(4).min(h4) {
                for xx in (x as usize >> 2)..((x + w) as usize).div_ceil(4).min(self.w4) {
                    self.decoded[yy * self.w4 + xx] = 0;
                }
            }
        }
    }

    #[inline]
    fn mark_decoded(&mut self, x: u32, y: u32, w: u32, h: u32) {
        if self.in_order {
            return;
        }
        let x4 = x as usize >> 2;
        let x4_end = ((x + w) as usize).div_ceil(4).min(self.w4);
        let end = ((y + h) as usize).div_ceil(4);
        let rows = y as usize >> 2..rows_in(end, self.w4, self.decoded.len());
        fill_units(
            &mut self.decoded,
            self.w4,
            x4..x4_end,
            rows,
            self.slice_mark,
        );
    }

    /// Availability of a luma sample position for intra prediction of the block at (`x`, `y`).
    /// Whether the luma sample (`xn`, `yn`) may be used to predict the block at (`x`, `y`)
    /// (§6.4.1): inside the picture, already reconstructed, in the same slice and tile. For
    /// encoders deriving the motion vector candidates of a block.
    pub fn is_available(&self, x: u32, y: u32, xn: i64, yn: i64) -> bool {
        self.available(x, y, xn, yn)
    }

    #[inline]
    fn available(&self, x: u32, y: u32, xn: i64, yn: i64) -> bool {
        let (pw, ph) = (
            self.sps.pic_width_in_luma_samples,
            self.sps.pic_height_in_luma_samples,
        );
        if xn < 0 || yn < 0 || xn >= i64::from(pw) || yn >= i64::from(ph) {
            return false;
        }
        let (xn, yn) = (xn as u32, yn as u32);
        if self.in_order {
            return is_before((xn >> 2, yn >> 2), (x >> 2, y >> 2), self.sps.log2_ctb_size);
        }
        if self.decoded[(yn as usize >> 2) * self.w4 + (xn as usize >> 2)] != self.slice_mark {
            return false;
        }
        if self.single_tile {
            return true;
        }
        let l = self.sps.log2_ctb_size;
        let w = self.layout.width;
        self.layout.tile_of_rs((yn >> l) * w + (xn >> l))
            == self.layout.tile_of_rs((y >> l) * w + (x >> l))
    }
}

// Only private methods live in this impl block.
#[allow(private_bounds)]
impl<'a, F: ReconFrame> Reconstructor<'a, F> {
    /// Intra prediction of an `n`×`n` block of component `c` at (`x0`, `y0`) (§8.4.4.2).
    #[allow(clippy::too_many_arguments)]
    fn predict(
        &self,
        c: usize,
        x0: u32,
        y0: u32,
        n: usize,
        mode: u8,
        transquant_bypass: bool,
        pred: &mut [i32],
    ) {
        let mut refs = [0i32; 4 * 32 + 1];
        let mut smooth = [0i32; 4 * 32 + 1];
        self.reference_samples_into(c, x0, y0, n, Neighbours::ALL, &mut refs);
        self.predict_with(c, n, mode, transquant_bypass, &refs, &mut smooth, pred);
    }

    /// Reference samples of a block, substituted where unavailable (§8.4.4.2.2): index 0 =
    /// p[-1][2n-1] (bottom of the left column) ... index 2n = p[-1][-1] ... index 4n =
    /// p[2n-1][-1] (right end of the top row). Writes `out[..4 * n + 1]`.
    fn reference_samples_into<V: Sum>(
        &self,
        c: usize,
        x0: u32,
        y0: u32,
        n: usize,
        needs: Neighbours,
        out: &mut [V; 4 * 32 + 1],
    ) {
        let (sw, sh) = if c == 0 {
            (1, 1)
        } else {
            self.sps.chroma_subsampling()
        };
        let plane = self.frame.plane(c);
        let stride = self.frame.widths()[c] as usize;
        let ph_c = self.frame.heights()[c] as usize;
        let (x0u, y0u) = (x0 as usize, y0 as usize);
        if self.single_tile && x0u > 0 && y0u > 0 && x0u + n <= stride && y0u + n <= ph_c {
            let (at, sub) = ((x0u, y0u), (sw as usize, sh as usize));
            let size = (stride, ph_c);
            if let Some(sides) = self.near_sides(n, size, at, sub, needs) {
                let at = (x0u, y0u - self.first[c]);
                return match n {
                    4 => near_references::<4, _, V>(plane, stride, at, sides, needs, out),
                    8 => near_references::<8, _, V>(plane, stride, at, sides, needs, out),
                    16 => near_references::<16, _, V>(plane, stride, at, sides, needs, out),
                    _ => near_references::<32, _, V>(plane, stride, at, sides, needs, out),
                };
            }
        }
        self.any_references(c, x0, y0, n, out);
    }

    /// [`Self::reference_samples_into`] whatever neighbours there are.
    #[inline(never)]
    fn any_references<V: Sum>(
        &self,
        c: usize,
        x0: u32,
        y0: u32,
        n: usize,
        out: &mut [V; 4 * 32 + 1],
    ) {
        let (sw, sh) = if c == 0 {
            (1, 1)
        } else {
            self.sps.chroma_subsampling()
        };
        let bit_depth = self.frame.bit_depth()[usize::from(c > 0)];
        let plane = self.frame.plane(c);
        let stride = self.frame.widths()[c] as usize;
        let ph_c = self.frame.heights()[c] as usize;
        let first = self.first[c];

        // Reference samples: index 0 = p[-1][2n-1] (bottom of the left column) ... index 2n =
        // p[-1][-1] ... index 4n = p[2n-1][-1] (right end of the top row), as in the
        // substitution order of §8.4.4.2.2.
        let total = 4 * n + 1;
        let refs = &mut out[..total];
        let mut avail_lo: u128 = 0;
        let mut avail_hi = false;
        // Availability is decided per 4×4 luma block, i.e. per run of `unit_x` (`unit_y`)
        // samples of this component along the top row (left column).
        let (unit_x, unit_y) = ((4 / sw).max(1) as usize, (4 / sh).max(1) as usize);
        let (x0u, y0u) = (x0 as usize, y0 as usize);
        let inside = x0u > 0 && y0u > 0 && x0u + 2 * n <= stride && y0u + 2 * n <= ph_c;
        if inside && self.single_tile && !self.in_order {
            let x4_left = ((x0u - 1) * sw as usize) >> 2;
            let y4_above = ((y0u - 1) * sh as usize) >> 2;
            let mut all_avail = true;
            let mut k = 0;
            while k < 2 * n {
                let y = y0u + k;
                let len = (unit_y - y % unit_y).min(2 * n - k);
                if self.decoded[((y * sh as usize) >> 2) * self.w4 + x4_left] == self.slice_mark {
                    for j in 0..len {
                        refs[2 * n - 1 - k - j] =
                            V::new(plane[(y - first + j) * stride + x0u - 1].to_i32());
                    }
                    avail_lo |= ((1u128 << len) - 1) << (2 * n - k - len);
                } else {
                    all_avail = false;
                }
                k += len;
            }
            if self.decoded[y4_above * self.w4 + x4_left] == self.slice_mark {
                refs[2 * n] = V::new(plane[(y0u - first - 1) * stride + x0u - 1].to_i32());
                avail_lo |= 1u128 << (2 * n);
            } else {
                all_avail = false;
            }
            let mut k = 0;
            while k < 2 * n {
                let x = x0u + k;
                let len = (unit_x - x % unit_x).min(2 * n - k);
                if self.decoded[y4_above * self.w4 + ((x * sw as usize) >> 2)] == self.slice_mark {
                    let row = (y0u - first - 1) * stride + x;
                    let start = 2 * n + 1 + k;
                    for (r, &v) in refs[start..start + len]
                        .iter_mut()
                        .zip(&plane[row..row + len])
                    {
                        *r = V::new(v.to_i32());
                    }
                    let end = start + len;
                    if end == 129 {
                        avail_hi = true;
                    }
                    let lo_len = end.min(128) - start;
                    if lo_len > 0 {
                        avail_lo |= ((1u128 << lo_len) - 1) << start;
                    }
                } else {
                    all_avail = false;
                }
                k += len;
            }
            if all_avail {
                return;
            }
        } else {
            let (xl, yl) = (x0 * sw, y0 * sh);
            let (sw64, sh64) = (i64::from(sw), i64::from(sh));
            let available = |xc: i64, yc: i64| self.available(xl, yl, xc * sw64, yc * sh64);
            // Left column, rows y0..y0+2n, stored from index 2n-1 downwards.
            let mut k = 0;
            while k < 2 * n {
                let y = y0u + k;
                let len = (unit_y - y % unit_y).min(2 * n - k);
                if available(i64::from(x0) - 1, y as i64) {
                    for j in 0..len {
                        refs[2 * n - 1 - k - j] =
                            V::new(plane[(y - first + j) * stride + x0u - 1].to_i32());
                    }
                    avail_lo |= ((1u128 << len) - 1) << (2 * n - k - len);
                }
                k += len;
            }
            // Corner.
            if available(i64::from(x0) - 1, i64::from(y0) - 1) {
                refs[2 * n] = V::new(plane[(y0u - first - 1) * stride + x0u - 1].to_i32());
                avail_lo |= 1u128 << (2 * n);
            }
            // Top row, columns x0..x0+2n, contiguous in the plane.
            let mut k = 0;
            while k < 2 * n {
                let x = x0u + k;
                let len = (unit_x - x % unit_x).min(2 * n - k);
                if available(x as i64, i64::from(y0) - 1) {
                    let row = (y0u - first - 1) * stride + x;
                    let start = 2 * n + 1 + k;
                    for (r, &v) in refs[start..start + len]
                        .iter_mut()
                        .zip(&plane[row..row + len])
                    {
                        *r = V::new(v.to_i32());
                    }
                    let end = start + len;
                    if end == 129 {
                        avail_hi = true;
                    }
                    let lo_len = end.min(128) - start;
                    if lo_len > 0 {
                        avail_lo |= ((1u128 << lo_len) - 1) << start;
                    }
                }
                k += len;
            }
        }
        if avail_lo == 0 && !avail_hi {
            refs.fill(V::new(1 << (bit_depth - 1)));
        } else {
            if (avail_lo & 1) == 0 {
                let first = if avail_lo != 0 {
                    avail_lo.trailing_zeros() as usize
                } else {
                    128
                };
                refs[0] = refs[first];
            }
            for i in 1..total {
                let set = if i < 128 {
                    (avail_lo >> i) & 1 != 0
                } else {
                    avail_hi
                };
                if !set {
                    refs[i] = refs[i - 1];
                }
            }
        }
    }

    /// Whether the samples after those above an `n`×`n` block, and after those on its left, are
    /// there. `None` unless it has all those next to it, and on each side all or none of the `n`
    /// that follow: most blocks do.
    #[inline]
    fn near_sides(
        &self,
        n: usize,
        (stride, height): (usize, usize),
        (x0, y0): (usize, usize),
        (sw, sh): (usize, usize),
        needs: Neighbours,
    ) -> Option<(bool, bool)> {
        let (x4, y4) = (|x: usize| (x * sw) >> 2, |y: usize| (y * sh) >> 2);
        // Nothing is present out of the picture, whose borders are often those of the block.
        let (fits_right, fits_below) = (x0 + 2 * n <= stride, y0 + 2 * n <= height);
        if !(fits_right || x0 + n == stride) || !(fits_below || y0 + n == height) {
            return None;
        }
        if self.in_order {
            let at = (x4(x0) as u32, y4(y0) as u32);
            let before = |x: usize, y: usize| {
                is_before((x4(x) as u32, y4(y) as u32), at, self.sps.log2_ctb_size)
            };
            return Some((
                fits_right && before(x0 + n, y0 - 1),
                fits_below && needs.below && before(x0 - 1, y0 + n),
            ));
        }
        self.marked_sides(
            n,
            (fits_right, fits_below && needs.below),
            (x0, y0),
            (sw, sh),
        )
    }

    /// [`near_sides`](Self::near_sides) from the marks on the decoded blocks, for the sides that
    /// `reads` tells.
    #[inline(never)]
    fn marked_sides(
        &self,
        n: usize,
        reads: (bool, bool),
        (x0, y0): (usize, usize),
        (sw, sh): (usize, usize),
    ) -> Option<(bool, bool)> {
        let (x4, y4) = (|x: usize| (x * sw) >> 2, |y: usize| (y * sh) >> 2);
        // Blocks are decoded in z-order: one of this size next to it is there as a whole or not at
        // all, unless intra prediction leaves out the inter blocks.
        let whole = !self.pps.constrained_intra_pred_flag;
        // Whether `count` units, one every `step`, are present, if they are alike.
        let alike = |mut at: usize, step: usize, count: usize| {
            let first = self.decoded[at] == self.slice_mark;
            if whole {
                return Some(first);
            }
            for _ in 1..count {
                at += step;
                if (self.decoded[at] == self.slice_mark) != first {
                    return None;
                }
            }
            Some(first)
        };
        let (left, w4) = (x4(x0 - 1), self.w4);
        let above = y4(y0 - 1) * w4;
        let (top, right, end) = (x4(x0), x4(x0 + n), x4(x0 + 2 * n - 1) + 1);
        let (side, below, bottom) = (y4(y0), y4(y0 + n), y4(y0 + 2 * n - 1) + 1);
        if self.decoded[above + left] != self.slice_mark
            || alike(above + top, 1, right - top) != Some(true)
            || alike(side * w4 + left, w4, below - side) != Some(true)
        {
            return None;
        }
        let has_right = if reads.0 {
            alike(above + right, 1, end - right)
        } else {
            Some(false)
        };
        let has_below = if reads.1 {
            alike(below * w4 + left, w4, bottom - below)
        } else {
            Some(false)
        };
        Some((has_right?, has_below?))
    }

    /// Intra prediction from reference samples (§8.4.4.2.3 to §8.4.4.2.6).
    #[allow(clippy::too_many_arguments)]
    fn predict_with<V: Sum>(
        &self,
        c: usize,
        n: usize,
        mode: u8,
        transquant_bypass: bool,
        all_refs: &[V; 4 * 32 + 1],
        smoothed: &mut [V; 4 * 32 + 1],
        pred: &mut [V],
    ) {
        let mut refs = all_refs;
        if self.takes_smoothed(c, n, mode) {
            self.smooth_references(c, n, all_refs, smoothed);
            refs = smoothed;
        }
        self.predict_mode(c, n, mode, transquant_bypass, refs, pred);
    }

    /// Whether some modes predict component `c` from filtered neighbouring samples (§8.4.4.2.3).
    fn smooths_references(&self, c: usize) -> bool {
        (c == 0 || self.sps.chroma_array_type() == 3)
            && !self.sps.range_extension.intra_smoothing_disabled_flag
    }

    /// Whether `mode` takes the filtered samples.
    fn takes_smoothed(&self, c: usize, n: usize, mode: u8) -> bool {
        // The modes that do for 4×4, 8×8, 16×16 and 32×32 blocks.
        const SMOOTHED: [u64; 4] = [0, smoothed(7), smoothed(1), smoothed(0)];
        SMOOTHED[(n.trailing_zeros() as usize - 2) & 3] >> mode & 1 != 0
            && self.smooths_references(c)
    }

    /// Filters the reference samples (§8.4.4.2.3).
    fn smooth_references<V: Sum>(
        &self,
        c: usize,
        n: usize,
        refs: &[V; 4 * 32 + 1],
        smoothed: &mut [V; 4 * 32 + 1],
    ) {
        let bit_depth = self.frame.bit_depth()[usize::from(c > 0)];
        let total = 4 * n + 1;
        let refs = &refs[..total];
        let left = |r: &[V], y: i32| r[(2 * n as i32 - 1 - y) as usize].int();
        let top = |r: &[V], x: i32| r[(2 * n as i32 + 1 + x) as usize].int();
        let corner = refs[2 * n].int();
        let n2 = 2 * n as i32;
        let bi_int = self.sps.strong_intra_smoothing_enabled_flag
            && c == 0
            && n == 32
            && (corner + top(refs, n2 - 1) - 2 * top(refs, n as i32 - 1)).abs()
                < (1 << (bit_depth - 5))
            && (corner + left(refs, n2 - 1) - 2 * left(refs, n as i32 - 1)).abs()
                < (1 << (bit_depth - 5));
        let f = &mut smoothed[..total];
        f[0] = refs[0];
        f[total - 1] = refs[total - 1];
        if bi_int {
            f[2 * n] = refs[2 * n];
            let (l63, t63) = (left(refs, 63), top(refs, 63));
            for y in 0..63 {
                f[(63 - y) as usize] = V::new(((63 - y) * corner + (y + 1) * l63 + 32) >> 6);
            }
            for x in 0..63 {
                f[(65 + x) as usize] = V::new(((63 - x) * corner + (x + 1) * t63 + 32) >> 6);
            }
        } else {
            for (dst, w) in f[1..total - 1].iter_mut().zip(refs.windows(3)) {
                let sum = w[0].plus(w[1]).plus(w[1]).plus(w[2]);
                *dst = sum.plus(V::new(2)).shift(2);
            }
        }
    }

    /// What a mode reads of the neighbours, besides those above the block.
    fn neighbours(&self, c: usize, n: usize, mode: u8, transquant_bypass: bool) -> Neighbours {
        if self.takes_smoothed(c, n, mode) {
            return Neighbours::ALL;
        }
        Neighbours {
            left: mode < 26 || mode == 26 && self.smooths_edges(c, n, mode, transquant_bypass),
            below: mode == 0 || (2..10).contains(&mode),
        }
    }

    /// Whether the DC (1), horizontal (10) or vertical (26) mode smooths the first line and column.
    fn smooths_edges(&self, c: usize, n: usize, mode: u8, transquant_bypass: bool) -> bool {
        // disableIntraBoundaryFilter (range extension) is about modes 10 and 26 (§8.4.4.2.6):
        // the DC mode (§8.4.4.2.5) keeps its filter. The flag of the SCC extension is about all.
        let implicit_rdpcm = self.sps.range_extension.implicit_rdpcm_enabled_flag;
        let disabled = self
            .sps
            .scc_extension
            .intra_boundary_filtering_disabled_flag;
        c == 0 && n < 32 && !disabled && (mode == 1 || !(implicit_rdpcm && transquant_bypass))
    }

    /// Intra prediction from the reference samples of the mode, filtered or not.
    fn predict_mode<V: Sum>(
        &self,
        c: usize,
        n: usize,
        mode: u8,
        transquant_bypass: bool,
        refs: &[V; 4 * 32 + 1],
        pred: &mut [V],
    ) {
        let bit_depth = self.frame.bit_depth()[usize::from(c > 0)];
        let total = 4 * n + 1;
        let refs = &refs[..total];
        // p[-1][y] = left(y), p[x][-1] = top(x), with -1 meaning the corner.
        let left = |r: &[V], y: i32| r[(2 * n as i32 - 1 - y) as usize];
        let top = |r: &[V], x: i32| r[(2 * n as i32 + 1 + x) as usize];

        let max = (1 << bit_depth) - 1;
        let n_i = n as i32;
        let log2n = n.trailing_zeros();
        match mode {
            0 => {
                // Planar.
                let (tr, bl) = (top(refs, n_i), left(refs, n_i));
                let tops = &refs[2 * n + 1..3 * n + 1];
                for (y, row) in pred.chunks_exact_mut(n).enumerate() {
                    let y = y as i32;
                    let l = left(refs, y);
                    let sides = V::new(n_i - 1).times(l).plus(V::new(y + 1).times(bl));
                    let row_base = sides.plus(tr).plus(V::new(n_i));
                    let dl = tr.minus(l);
                    let ym = V::new(n_i - 1 - y);
                    for (x, (o, &t)) in row.iter_mut().zip(tops).enumerate() {
                        let sum = row_base.plus(V::new(x as i32).times(dl));
                        *o = sum.plus(ym.times(t)).shift(log2n + 1);
                    }
                }
            }
            1 | 10 | 26 => {
                let edges = self.smooths_edges(c, n, mode, transquant_bypass);
                copy_neighbours(n, mode, refs, edges.then_some(max), V::new, pred, n);
            }
            _ => match n {
                4 => predict_angular::<4, V>(refs, mode, pred),
                8 => predict_angular::<8, V>(refs, mode, pred),
                16 => predict_angular::<16, V>(refs, mode, pred),
                _ => predict_angular::<32, V>(refs, mode, pred),
            },
        }
    }

    /// Range extension tools for blocks coded without transform (transform skip or
    /// transquant bypass): 180° rotation of intra 4×4 blocks, then RDPCM, the residual
    /// accumulated along a direction: implicit for intra horizontal/vertical blocks,
    /// explicit (signalled) for inter blocks.
    fn rotate_and_rdpcm(&self, tb: &TransformBlock<'_>, r: &mut [i32]) {
        let n = 1usize << tb.log2_size;
        let ext = &self.sps.range_extension;
        let vertical = if tb.inter {
            tb.explicit_rdpcm
        } else {
            if ext.transform_skip_rotation_enabled_flag && n == 4 {
                r.reverse();
            }
            match tb.intra_mode {
                10 if ext.implicit_rdpcm_enabled_flag => Some(false),
                26 if ext.implicit_rdpcm_enabled_flag => Some(true),
                _ => None,
            }
        };
        match vertical {
            Some(false) => {
                for y in 0..n {
                    for x in 1..n {
                        r[y * n + x] += r[y * n + x - 1];
                    }
                }
            }
            Some(true) => {
                for y in 1..n {
                    for x in 0..n {
                        r[y * n + x] += r[(y - 1) * n + x];
                    }
                }
            }
            None => {}
        }
    }

    /// `levelScale[qP % 6] << (qP / 6)` (§8.6.4.1), with the quantization parameter of §8.6.1.
    fn level_scale(&self, tb: &TransformBlock<'_>) -> i64 {
        const LEVEL_SCALE: [i64; 6] = [40, 45, 51, 57, 64, 72];
        let c = usize::from(tb.c_idx);
        let qp_bd_y = 6 * (i32::from(self.sps.bit_depth_luma) - 8);
        let qp_bd_c = 6 * (i32::from(self.sps.bit_depth_chroma) - 8);
        let qp = if c == 0 {
            let qp = tb.qp_y + qp_bd_y;
            if self.act {
                (qp + self.act_qp_offsets[0]).clamp(0, 51 + qp_bd_y)
            } else {
                qp
            }
        } else {
            let (pps_off, slice_off) = if self.act {
                (0, self.act_qp_offsets[c])
            } else if c == 1 {
                (
                    i32::from(self.pps.pps_cb_qp_offset),
                    self.slice_cb_qp_offset,
                )
            } else {
                (
                    i32::from(self.pps.pps_cr_qp_offset),
                    self.slice_cr_qp_offset,
                )
            };
            let qpi =
                (tb.qp_y + pps_off + slice_off + i32::from(tb.cu_qp_offset)).clamp(-qp_bd_c, 57);
            let qpc = if self.sps.chroma_array_type() == 1 {
                match qpi {
                    ..30 => qpi,
                    30..=43 => [29, 30, 31, 32, 33, 33, 34, 34, 35, 35, 36, 36, 37, 37]
                        [(qpi - 30) as usize],
                    _ => qpi - 6,
                }
            } else {
                qpi.min(51)
            };
            qpc + qp_bd_c
        };
        LEVEL_SCALE[(qp % 6) as usize] << (qp / 6)
    }

    /// See [`Sink::scaling`]. Levels not to scale, or with more than 16 bits, stay for `residual`.
    fn sink_scaling(&self, tb: &TransformBlock<'_>) -> Option<Scaling<'_>> {
        let extended = self.sps.range_extension.extended_precision_processing_flag;
        if tb.transquant_bypass || extended {
            return None;
        }
        let n = 1usize << tb.log2_size;
        let c = usize::from(tb.c_idx);
        Some(Scaling {
            factors: if self.factors.is_empty() {
                &[]
            } else {
                &self.factors[factors_start(n, c + if tb.inter { 3 } else { 0 })..][..n * n]
            },
            scale: self.level_scale(tb),
            shift: u32::from(self.frame.bit_depth()[usize::from(c > 0)] + tb.log2_size) - 5,
        })
    }

    /// Computes the residual of a block from its coefficients (§8.6.2 to §8.6.4).
    /// `d` and `g_buf` are scratch buffers of at least `n * n` values.
    fn residual(
        &self,
        tb: &TransformBlock<'_>,
        coeffs: &[i32],
        out: &mut [i32],
        d: &mut [i32],
        g_buf: &mut [i32],
    ) {
        let n = 1usize << tb.log2_size;
        let c = usize::from(tb.c_idx);
        if tb.transquant_bypass {
            out[..n * n].copy_from_slice(&coeffs[..n * n]);
            self.rotate_and_rdpcm(tb, &mut out[..n * n]);
            return;
        }
        let bit_depth = i32::from(self.frame.bit_depth()[usize::from(c > 0)]);

        // Scaling (§8.6.4.1), if it was not done as the levels were read.
        let extended = self.sps.range_extension.extended_precision_processing_flag;
        let log2_tr = if extended { 15.max(bit_depth + 6) } else { 15 };
        let coeff_min = -(1i64 << log2_tr);
        let coeff_max = (1i64 << log2_tr) - 1;
        let bd_shift = bit_depth + i32::from(tb.log2_size) + 10 - log2_tr;
        // Only the rectangle holding the non-zero coefficients is scaled, padded with zeros to
        // the width the transform reads; transform skip uses the whole block, and so does the DST: its
        // few products cost less than choosing them.
        let dst = c == 0 && n == 4 && !tb.inter;
        let (cols, rows) = if tb.transform_skip || dst {
            (n, n)
        } else {
            let (c, r) = tb.coeff_bounds;
            (usize::from(c).clamp(1, n), usize::from(r).clamp(1, n))
        };
        let d = if tb.scaled {
            &coeffs[..n * n]
        } else {
            let flat = self.factors.is_empty() || (tb.transform_skip && n > 4);
            // matrixId: intra Y, Cb, Cr then inter Y, Cb, Cr (Table 7-4).
            let matrix_id = c + if tb.inter { 3 } else { 0 };
            let width = if tb.transform_skip {
                n
            } else {
                (cols.div_ceil(4) * 4).min(n)
            };
            let d = &mut d[..n * n];
            let rnd = 1i64 << (bd_shift - 1);
            let scale = self.level_scale(tb);
            let flat_factor = 16 * scale;
            if flat {
                if !extended && flat_factor <= 65000 {
                    let ff = flat_factor as i32;
                    let rnd32 = rnd as i32;
                    for (src, dst) in coeffs.chunks_exact(n).zip(d.chunks_exact_mut(n)).take(rows) {
                        dst[cols..width].fill(0);
                        for (&level, o) in src[..cols].iter().zip(&mut dst[..cols]) {
                            *o = ((level * ff + rnd32) >> bd_shift).clamp(-32768, 32767);
                        }
                    }
                } else {
                    for (src, dst) in coeffs.chunks_exact(n).zip(d.chunks_exact_mut(n)).take(rows) {
                        dst[cols..width].fill(0);
                        for (&level, o) in src[..cols].iter().zip(&mut dst[..cols]) {
                            *o = ((i64::from(level) * flat_factor + rnd) >> bd_shift)
                                .clamp(coeff_min, coeff_max)
                                as i32;
                        }
                    }
                }
            } else {
                let factors = &self.factors[factors_start(n, matrix_id)..][..n * n];
                // Past `cols`, coefficients are zero, and so is their scaled value.
                let blocks = || {
                    coeffs
                        .chunks_exact(n)
                        .zip(factors.chunks_exact(n))
                        .take(rows)
                        .map(|(src, m)| src[..width].chunks_exact(4).zip(m.chunks_exact(4)))
                };
                if !extended {
                    let (scale32, rnd32) = (scale as i32, rnd as i32);
                    let mut bits = 0;
                    for (dst, row) in d.chunks_exact_mut(n).zip(blocks()) {
                        for (o, (level, m)) in dst.chunks_exact_mut(4).zip(row) {
                            for k in 0..4 {
                                bits |= level[k] ^ (level[k] >> 31);
                                let factor = i32::from(m[k]).wrapping_mul(scale32);
                                let v = level[k].wrapping_mul(factor).wrapping_add(rnd32);
                                o[k] = (v >> bd_shift).clamp(-32768, 32767);
                            }
                        }
                    }
                    // Levels this large are rare: 32 bits may not have been enough.
                    if (i64::from(bits) + 1) * 255 * scale + rnd > i64::from(i32::MAX) {
                        for (dst, row) in d.chunks_exact_mut(n).zip(blocks()) {
                            for (o, (level, m)) in dst.chunks_exact_mut(4).zip(row) {
                                for k in 0..4 {
                                    let v = i64::from(level[k]) * (i64::from(m[k]) * scale) + rnd;
                                    o[k] = (v >> bd_shift).clamp(-32768, 32767) as i32;
                                }
                            }
                        }
                    }
                } else {
                    for (dst, row) in d.chunks_exact_mut(n).zip(blocks()) {
                        for (o, (level, m)) in dst.chunks_exact_mut(4).zip(row) {
                            for k in 0..4 {
                                let v = i64::from(level[k]) * (i64::from(m[k]) * scale) + rnd;
                                o[k] = (v >> bd_shift).clamp(coeff_min, coeff_max) as i32;
                            }
                        }
                    }
                }
            }
            d
        };

        let bd_shift2 = (20 - bit_depth).max(if extended { 11 } else { 0 });
        let rnd2 = if bd_shift2 > 0 {
            1i64 << (bd_shift2 - 1)
        } else {
            0
        };
        if tb.transform_skip {
            let ts_shift = 5 + i32::from(tb.log2_size);
            for (o, &v) in out.iter_mut().zip(d.iter()) {
                *o = (((i64::from(v) << ts_shift) + rnd2) >> bd_shift2) as i32;
            }
            self.rotate_and_rdpcm(tb, &mut out[..n * n]);
            return;
        }

        // Inverse transform (§8.6.4.2): columns, clip, then rows, over the non-zero rectangle.
        if cols == 1 && rows == 1 && !dst {
            // DC only: every DCT basis row 0 coefficient is 64, so the residual is constant.
            let t = ((64 * i64::from(d[0]) + 64) >> 7).clamp(coeff_min, coeff_max);
            out[..n * n].fill(((64 * t + rnd2) >> bd_shift2) as i32);
            return;
        }
        let out = &mut out[..n * n];
        if log2_tr > 15 {
            match n {
                4 if dst => inverse_2d_extended::<4, false>(
                    d, g_buf, rows, cols, bd_shift2, coeff_min, coeff_max, out,
                ),
                4 => inverse_2d_extended::<4, true>(
                    d, g_buf, rows, cols, bd_shift2, coeff_min, coeff_max, out,
                ),
                8 => inverse_2d_extended::<8, true>(
                    d, g_buf, rows, cols, bd_shift2, coeff_min, coeff_max, out,
                ),
                16 => inverse_2d_extended::<16, true>(
                    d, g_buf, rows, cols, bd_shift2, coeff_min, coeff_max, out,
                ),
                _ => inverse_2d_extended::<32, true>(
                    d, g_buf, rows, cols, bd_shift2, coeff_min, coeff_max, out,
                ),
            }
        } else {
            match n {
                4 if dst => inverse_2d::<4, false, _>(&DST4, d, g_buf, 4, 4, bd_shift2, out),
                4 => inverse_2d::<4, true, _>(&DCT4, d, g_buf, rows, cols, bd_shift2, out),
                8 => inverse_2d::<8, true, _>(&DCT8, d, g_buf, rows, cols, bd_shift2, out),
                16 => inverse_2d::<16, true, _>(&DCT16, d, g_buf, rows, cols, bd_shift2, out),
                _ => inverse_2d::<32, true, _>(&DCT32, d, g_buf, rows, cols, bd_shift2, out),
            }
        }
    }

    /// The residual of an intra block of 4×4, two rows after the other. In 16 bits: beyond, the sample
    /// is the smallest or the largest anyway.
    #[inline(always)]
    fn square_residual(&self, tb: &TransformBlock<'_>, coeffs: &[i32]) -> [[i16; 8]; 2] {
        if cfg!(target_arch = "x86_64") && tb.scaled && !tb.transform_skip {
            let coeffs = coeffs.first_chunk().expect("16 coefficients");
            let bit_depth = self.frame.bit_depth()[usize::from(tb.c_idx > 0)];
            return pairs::inverse_square(coeffs, tb.c_idx == 0, 20 - i32::from(bit_depth));
        }
        let mut residual = [0; 16];
        self.residual(tb, coeffs, &mut residual, &mut [0; 16], &mut [0; 16]);
        let two =
            |y: usize| std::array::from_fn(|i| residual[8 * y + i].clamp(-32768, 32767) as i16);
        [two(0), two(1)]
    }

    /// [`predict_square`] of a transform block of 4×4, if it has the neighbours of most blocks.
    #[inline]
    fn square_rows(&self, tb: &TransformBlock<'_>, max: i32) -> Option<[u64; 4]> {
        let (c, at) = (usize::from(tb.c_idx), (tb.x as usize, tb.y as usize));
        let stride = self.frame.widths()[c] as usize;
        let height = self.frame.heights()[c] as usize;
        let inside = at.0 > 0 && at.1 > 0 && at.0 + 4 <= stride && at.1 + 4 <= height;
        if !inside || !self.single_tile {
            return None;
        }
        let (sw, sh) = if c == 0 {
            (1, 1)
        } else {
            self.sps.chroma_subsampling()
        };
        let needs = self.neighbours(c, 4, tb.intra_mode, tb.transquant_bypass);
        let sub = (sw as usize, sh as usize);
        let sides = self.near_sides(4, (stride, height), at, sub, needs)?;
        let plane = self.frame.plane(c);
        let edges = self.smooths_edges(c, 4, tb.intra_mode, tb.transquant_bypass);
        let edges = edges.then_some(max);
        Some(predict_square(
            plane,
            stride,
            (at.0, at.1 - self.first[c]),
            sides,
            tb.intra_mode,
            edges,
        ))
    }

    /// Decodes an intra block of 4×4 as [`transform_block_impl`](Self::transform_block_impl), if it
    /// is like most of them. The buffers and the loops of the other sizes cost it more than its samples.
    #[inline(never)]
    fn square_block(&mut self, tb: &TransformBlock<'_>, max: i32) -> bool {
        let Some(rows) = self.square_rows(tb, max) else {
            return false;
        };
        let (c, (x, y)) = (usize::from(tb.c_idx), (tb.x as usize, tb.y as usize));
        let residual = tb
            .coeffs
            .map_or([[0; 8]; 2], |coeffs| self.square_residual(tb, coeffs));
        let pred = std::array::from_fn(|i| (rows[i / 4] >> (16 * (i % 4))) as u16);
        let samples = add_square::<F::Sample>(&pred, &residual, max);
        let stride = self.frame.widths()[c] as usize;
        let start = (y - self.first[c]) * stride + x;
        let block = &mut self.frame.plane_mut(c)[start..];
        for (y, row) in samples.as_chunks::<4>().0.iter().enumerate() {
            block[y * stride..][..4].copy_from_slice(row);
        }
        if c == 0 {
            if !self.in_order {
                self.decoded[(y >> 2) * self.w4 + (x >> 2)] = self.slice_mark;
            }
            let info = &mut self.filter_info;
            let at = (y >> 2) * info.w4 + (x >> 2);
            info.marks[at] |= 3;
        }
        true
    }

    /// Intra prediction of a block without residual, `out` being a buffer.
    fn predict_in_picture<V: Sum>(&mut self, tb: &TransformBlock<'_>, out: &mut [V], max: i32) {
        let (n, c) = (1usize << tb.log2_size, usize::from(tb.c_idx));
        let stride = self.frame.widths()[c] as usize;
        let start = (tb.y as usize - self.first[c]) * stride + tb.x as usize;
        let mode = tb.intra_mode;
        if !matches!(mode, 1 | 10 | 26) {
            self.predict_samples(tb, out);
            let block = &mut self.frame.plane_mut(c)[start..];
            store_block(n, block, stride, out, None::<&[i32]>, max);
            return;
        }
        let refs = out
            .first_chunk_mut()
            .expect("a buffer of `PREDICTED` values");
        let needs = self.neighbours(c, n, mode, tb.transquant_bypass);
        self.reference_samples_into(c, tb.x, tb.y, n, needs, refs);
        let edges = self.smooths_edges(c, n, mode, tb.transquant_bypass);
        let block = &mut self.frame.plane_mut(c)[start..];
        let put = F::Sample::from_in_range;
        copy_neighbours(n, mode, refs, edges.then_some(max), put, block, stride);
    }

    /// The intra prediction of a transform block, at the start of `out`, of [`PREDICTED`] values
    /// at least.
    fn predict_samples<V: Sum>(&self, tb: &TransformBlock<'_>, out: &mut [V]) {
        let (n, c) = (1usize << tb.log2_size, usize::from(tb.c_idx));
        let (pred, neighbours) = out[..PREDICTED].split_at_mut(32 * 32);
        let [refs, smoothed] = neighbours.as_chunks_mut::<{ 4 * 32 + 1 }>().0 else {
            unreachable!("a buffer of `PREDICTED` values");
        };
        let needs = self.neighbours(c, n, tb.intra_mode, tb.transquant_bypass);
        self.reference_samples_into(c, tb.x, tb.y, n, needs, refs);
        let pred = &mut pred[..n * n];
        let bypass = tb.transquant_bypass;
        self.predict_with(c, n, tb.intra_mode, bypass, refs, smoothed, pred);
    }

    /// Predicts a block of at most 10 bits, unless it is an inter one, already predicted, and adds
    /// its residual, in 16 bits: beyond, the samples are the smallest or the largest anyway.
    fn transformed_block<const N: usize>(&mut self, tb: &TransformBlock<'_>, d: &[i32], max: i32) {
        let mut predicted = std::mem::take(&mut self.predicted);
        if !tb.inter {
            self.predict_samples(tb, &mut predicted);
        }
        let mut residual = [[0i16; N]; N];
        let out = residual.as_flattened_mut();
        let c = usize::from(tb.c_idx);
        let shift = 20 - i32::from(self.frame.bit_depth()[usize::from(c > 0)]);
        let [cols, rows] =
            [tb.coeff_bounds.0, tb.coeff_bounds.1].map(|n| usize::from(n).clamp(1, N));
        match N {
            4 if c == 0 && !tb.inter => {
                inverse_2d::<4, false, _>(&DST4, d, &mut [0; 16], 4, 4, shift, out);
            }
            4 => inverse_2d::<4, true, _>(&DCT4, d, &mut [0; 16], rows, cols, shift, out),
            8 => inverse_2d::<8, true, _>(&DCT8, d, &mut [], rows, cols, shift, out),
            16 => inverse_2d::<16, true, _>(&DCT16, d, &mut [], rows, cols, shift, out),
            _ => inverse_2d::<32, true, _>(&DCT32, d, &mut [], rows, cols, shift, out),
        }
        let stride = self.frame.widths()[c] as usize;
        let start = (tb.y as usize - self.first[c]) * stride + tb.x as usize;
        let block = &mut self.frame.plane_mut(c)[start..];
        let residual = residual.as_flattened();
        if tb.inter {
            add_block_of::<N, _, _>(block, stride, residual, max);
        } else {
            store_block_of::<N, _, _, _>(block, stride, &predicted, Some(residual), max);
        }
        self.predicted = predicted;
    }

    #[inline(never)]
    fn transform_block_impl(&mut self, tb: &TransformBlock<'_>, prediction: Option<&[i32]>) {
        let n = 1usize << tb.log2_size;
        let c = usize::from(tb.c_idx);
        let ccp = self
            .pps
            .range_extension
            .cross_component_prediction_enabled_flag;
        let max = (1i32 << self.frame.bit_depth()[usize::from(c > 0)]) - 1;
        if tb.coeffs.is_none() && (c == 0 || tb.res_scale_val == 0) {
            if c == 0 && ccp {
                self.luma_residual[..n * n].fill(0);
            }
            if !(tb.inter && prediction.is_none()) {
                let stride = self.frame.widths()[c] as usize;
                let start = (tb.y as usize - self.first[c]) * stride + tb.x as usize;
                if let Some(p) = prediction {
                    let block = &mut self.frame.plane_mut(c)[start..];
                    store_block(n, block, stride, &p[..n * n], None::<&[i32]>, max);
                } else if max < 1 << 10 {
                    let mut pred = std::mem::take(&mut self.predicted);
                    self.predict_in_picture(tb, &mut pred, max);
                    self.predicted = pred;
                } else {
                    let mut scratch = std::mem::take(&mut self.scratch);
                    self.predict_in_picture(tb, &mut scratch, max);
                    self.scratch = scratch;
                }
            }
            if c == 0 {
                self.mark_block(tb);
            }
            return;
        }
        if let Some(coeffs) = tb.coeffs
            && cfg!(target_arch = "x86_64")
            && prediction.is_none()
            && !(ccp || tb.transform_skip)
            && tb.scaled
            && max < 1 << 10
        {
            match n {
                4 => self.transformed_block::<4>(tb, coeffs, max),
                8 => self.transformed_block::<8>(tb, coeffs, max),
                16 => self.transformed_block::<16>(tb, coeffs, max),
                _ => self.transformed_block::<32>(tb, coeffs, max),
            }
            if c == 0 {
                self.mark_block(tb);
                self.mark_coded(tb);
            }
            return;
        }
        let mut scratch = std::mem::take(&mut self.scratch);
        let mut predicted = std::mem::take(&mut self.predicted);
        let (pred, rest) = scratch.split_at_mut(PREDICTED);
        let (residual, rest) = rest.split_at_mut(32 * 32);
        let (d, g_buf) = rest.split_at_mut(32 * 32);
        let residual = &mut residual[..n * n];
        let prediction = match prediction {
            Some(p) => Prediction::Wide(&p[..n * n]),
            None if tb.inter => Prediction::InPicture,
            None if max < 1 << 10 => {
                self.predict_samples(tb, &mut predicted);
                Prediction::Narrow(&predicted)
            }
            None => {
                self.predict_samples(tb, pred);
                Prediction::Wide(pred)
            }
        };

        self.whole_residual(tb, residual, d, g_buf);

        let stride = self.frame.widths()[c] as usize;
        let start = (tb.y as usize - self.first[c]) * stride + tb.x as usize;
        let block = &mut self.frame.plane_mut(c)[start..];
        match prediction {
            Prediction::Wide(p) => store_block(n, block, stride, p, Some(residual), max),
            Prediction::Narrow(p) => store_block(n, block, stride, p, Some(residual), max),
            Prediction::InPicture => add_block(n, block, stride, residual, max),
        }
        (self.scratch, self.predicted) = (scratch, predicted);
        if c == 0 {
            self.mark_block(tb);
            self.mark_coded(tb);
        }
    }

    /// Marks a luma transform block for intra prediction and the deblocking filter.
    fn mark_block(&mut self, tb: &TransformBlock<'_>) {
        let n = 1 << tb.log2_size;
        // With constrained intra prediction, inter samples are never intra references.
        if !(tb.inter && self.pps.constrained_intra_pred_flag) {
            self.mark_decoded(tb.x, tb.y, n, n);
        }
        self.mark_edges(tb.x, tb.y, n, n);
    }

    /// Marks a luma transform block that has coefficients. The edges of intra blocks are filtered
    /// whatever they have.
    fn mark_coded(&mut self, tb: &TransformBlock<'_>) {
        if tb.coeffs.is_some() && tb.inter {
            let n = 1usize << tb.log2_size;
            let info = &mut self.filter_info;
            let x4 = tb.x as usize >> 2;
            let x4_end = (tb.x as usize + n).div_ceil(4).min(info.w4);
            let rows = tb.y as usize >> 2..(tb.y as usize + n).div_ceil(4).min(info.h4);
            each_unit(&mut info.marks, info.w4, x4..x4_end, rows, |marks| {
                *marks |= CODED
            });
        }
    }

    /// The residual of a block, with what cross-component prediction adds to it (§8.6.6). That of
    /// luma is kept for it. `d` and `g_buf` are as in [`residual`](Self::residual).
    #[inline]
    fn whole_residual(
        &mut self,
        tb: &TransformBlock<'_>,
        residual: &mut [i32],
        d: &mut [i32],
        g_buf: &mut [i32],
    ) {
        let c = usize::from(tb.c_idx);
        if let Some(coeffs) = tb.coeffs {
            self.residual(tb, coeffs, residual, d, g_buf);
        } else {
            residual.fill(0);
        }
        let range = &self.pps.range_extension;
        if c == 0 && range.cross_component_prediction_enabled_flag {
            self.luma_residual[..residual.len()].copy_from_slice(residual);
        }
        if c > 0 && tb.res_scale_val != 0 {
            let (bd_y, bd_c) = (
                i32::from(self.frame.bit_depth()[0]),
                i32::from(self.frame.bit_depth()[1]),
            );
            for (r, &ry) in residual.iter_mut().zip(&self.luma_residual) {
                // i64: a forged residual shifted by a 16-bit bd_c overflows i32.
                let v = (i64::from(tb.res_scale_val) * ((i64::from(ry) << bd_c) >> bd_y)) >> 3;
                *r = r.wrapping_add(v as i32);
            }
        }
    }

    /// A transform block of a unit whose residual is in another colour space (§8.6.8): it is
    /// predicted at once, and the residuals of the three planes are added after the last one.
    #[inline(never)]
    fn act_block(&mut self, tb: &TransformBlock<'_>) {
        let (n, c) = (1usize << tb.log2_size, usize::from(tb.c_idx));
        let len = n * n;
        let prediction = TransformBlock {
            coeffs: None,
            res_scale_val: 0,
            ..*tb
        };
        self.transform_block_impl(&prediction, None);
        if c == 0 {
            self.mark_coded(tb);
        }
        let mut residuals = std::mem::take(&mut self.act_residual);
        residuals.resize(3 * 32 * 32, 0);
        let mut scratch = std::mem::take(&mut self.scratch);
        let (d, g_buf) = scratch.split_at_mut(32 * 32);
        self.whole_residual(tb, &mut residuals[c * len..][..len], d, g_buf);
        self.scratch = scratch;
        if c == 2 {
            let depths = self.frame.bit_depth().map(i32::from);
            let [y, cb, cr] = [0, 1, 2].map(|c| c * len);
            let extended = self.sps.range_extension.extended_precision_processing_flag;
            let limit = depths.map(|depth| 1i32 << if extended { 15.max(depth + 6) } else { 15 });
            // Both at the higher bit depth, and one bit more for chroma, unless lossless.
            let up = depths.map(|depth| depths[0].max(depths[1]) - depth);
            let (shift, one) = if tb.transquant_bypass {
                ([0; 2], 0)
            } else {
                (up, 1)
            };
            let half = shift.map(|s| 1 << s >> 1);
            for i in 0..len {
                let clip = |v: i32, c: usize| v.clamp(-limit[c], limit[c] - 1);
                let luma = clip(residuals[y + i], 0) << shift[0];
                let [cg, co] = [cb, cr].map(|at| clip(residuals[at + i], 1) << (shift[1] + one));
                let t = luma - (cg >> 1);
                let b = t - (co >> 1);
                residuals[y + i] = (t + cg + half[0]) >> shift[0];
                residuals[cb + i] = (b + half[1]) >> shift[1];
                residuals[cr + i] = (b + co + half[1]) >> shift[1];
            }
            for c in 0..3 {
                let max = (1i32 << depths[usize::from(c > 0)]) - 1;
                let stride = self.frame.widths()[c] as usize;
                let start = (tb.y as usize - self.first[c]) * stride + tb.x as usize;
                let block = &mut self.frame.plane_mut(c)[start..];
                let rows = residuals[c * len..][..len].chunks_exact(n);
                for (line, row) in block.chunks_mut(stride).zip(rows) {
                    for (o, &r) in line.iter_mut().zip(row) {
                        *o = F::Sample::from_clamped(o.to_i32() + r, max);
                    }
                }
            }
        }
        self.act_residual = residuals;
    }

    /// See [`Sink::palette`] (§8.4.4.2.7).
    fn sink_palette(&mut self, tb: &TransformBlock<'_>, samples: &PaletteSamples<'_>) {
        let c = usize::from(tb.c_idx);
        self.act = false;
        let scale = self.level_scale(tb);
        let max = (1i32 << self.frame.bit_depth()[usize::from(c > 0)]) - 1;
        let stride = self.frame.widths()[c] as usize;
        let start = (tb.y as usize - self.first[c]) * stride + tb.x as usize;
        let block = &mut self.frame.plane_mut(c)[start..];
        let rows = (samples.values.chunks_exact(samples.width))
            .zip(samples.coded.chunks_exact(samples.width));
        for (line, (values, coded)) in block.chunks_mut(stride).zip(rows) {
            for (o, (&v, &coded)) in line.iter_mut().zip(values.iter().zip(coded)) {
                let v = if coded && !tb.transquant_bypass {
                    ((i64::from(v) * scale + 32) >> 6).min(i64::from(max)) as i32
                } else {
                    v as i32
                };
                *o = F::Sample::from_clamped(v, max);
            }
        }
        if c == 0 {
            let size = 1u32 << tb.log2_size;
            self.mark_decoded(tb.x, tb.y, size, size);
            let info = &mut self.filter_info;
            if info.palette.is_empty() {
                info.palette.resize(info.w4 * info.h4, false);
            }
            let x4 = tb.x as usize >> 2;
            let x4_end = ((tb.x + size) as usize).div_ceil(4).min(info.w4);
            let rows = tb.y as usize >> 2..((tb.y + size) as usize).div_ceil(4).min(info.h4);
            fill_units(&mut info.palette, info.w4, x4..x4_end, rows, true);
        }
    }

    /// Predicts component `c` of an inter block from the pictures `used` by each list. `lines`: from
    /// those of the picture to those of its references, and the first that the plane holds.
    fn predict_plane<P: inter::Prediction>(
        frame: &mut F,
        lines: (i32, usize),
        pu: &PredictionUnit,
        c: usize,
        sub: (u32, u32),
        used: &[Option<UsedReference<'_>>; 2],
        buf: &mut Vec<P>,
    ) {
        let (x, y, w, h) = if c == 0 {
            (pu.x, pu.y, pu.w, pu.h)
        } else {
            let [x, w] = [pu.x, pu.w].map(|v| inter::per(v, sub.0));
            let [y, h] = [pu.y, pu.h].map(|v| inter::per(v, sub.1));
            (x, y, w, h)
        };
        let (w, h) = (w as usize, h as usize);
        buf.resize(2 * 64 * 64 + inter::ROWS, P::default());
        let (rows, out) = buf.split_at_mut(inter::ROWS);
        let (out0, out1) = out.split_at_mut(64 * 64);
        let mut out = [&mut out0[..w * h], &mut out1[..w * h]];
        let bit_depth = frame.bit_depth()[usize::from(c > 0)];
        let stride = frame.widths()[c] as usize;
        for ((used, out), &mv) in used.iter().zip(&mut out).zip(&pu.motion.mv) {
            if let Some((reference, _)) = used {
                let goal = inter::Kept {
                    rows: &mut *rows,
                    out,
                };
                if let Samples::Current = reference {
                    // The parser checked that the samples are there: only the edges of the picture
                    // need more, and the lines that `grow` has yet to add do not.
                    let plane = &frame.plane(c);
                    let size = (stride, plane.len() / stride);
                    let block = (pu.x, pu.y, pu.w, pu.h);
                    inter::predict_from_plane(plane, size, bit_depth, c, block, mv, sub, goal);
                } else {
                    let y = pu.y.wrapping_add_signed(lines.0);
                    reference.predict(c, (pu.x, y, pu.w, pu.h), mv, sub, goal);
                }
            }
        }
        let weights = explicit_weights(used, c);
        let plane = &mut frame.plane_mut(c)[(y as usize - lines.1) * stride + x as usize..];
        for (y, dst) in plane.chunks_mut(stride).take(h).enumerate() {
            let row = |l: usize| used[l].is_some().then(|| &out[l][y * w..][..w]);
            P::weight(&mut dst[..w], [row(0), row(1)], weights, bit_depth);
        }
    }

    /// Like [`predict_plane`](Self::predict_plane), straight into the picture: for predictions from
    /// other pictures of at most 12 bits.
    #[inline]
    fn draw_plane(
        frame: &mut F,
        lines: (i32, usize),
        pu: &PredictionUnit,
        c: usize,
        sub: (u32, u32),
        used: &[Option<UsedReference<'_>>; 2],
        buf: &mut Vec<i16>,
    ) {
        let (x, y, w, h) = if c == 0 {
            (pu.x, pu.y, pu.w, pu.h)
        } else {
            let [x, w] = [pu.x, pu.w].map(|v| inter::per(v, sub.0));
            let [y, h] = [pu.y, pu.h].map(|v| inter::per(v, sub.1));
            (x, y, w, h)
        };
        buf.resize(2 * 64 * 64 + inter::ROWS, 0);
        let (rows, first) = buf.split_at_mut(inter::ROWS);
        let first = &mut first[..(w * h) as usize];
        let bit_depth = frame.bit_depth()[usize::from(c > 0)];
        let stride = frame.widths()[c] as usize;
        let block = (pu.x, pu.y.wrapping_add_signed(lines.0), pu.w, pu.h);
        let mut predictions = used.iter().zip(pu.motion.mv);
        let mut next = || predictions.find_map(|(used, mv)| Some((used.as_ref()?.0, mv)));
        let Some(mut last) = next() else { return };
        let mut weights = explicit_weights(used, c);
        if weights[1].is_none() {
            weights.swap(0, 1);
        }
        let mut averaged = None;
        if let Some(second) = next() {
            let (reference, mv) = std::mem::replace(&mut last, second);
            let rows = &mut *rows;
            let goal = inter::Kept {
                rows,
                out: &mut *first,
            };
            reference.predict(c, block, mv, sub, goal);
            averaged = Some(&*first);
        }
        let goal = inter16::Drawn {
            rows,
            first: averaged,
            weights,
            out: &mut frame.plane_mut(c)[(y as usize - lines.1) * stride + x as usize..],
            stride,
            bit_depth,
        };
        last.0.predict(c, block, last.1, sub, goal);
    }

    /// Motion compensated prediction of an inter block (§8.5.3.3), written into the picture.
    fn predict_inter(&mut self, pu: &PredictionUnit) -> Result<(), Error> {
        let m = pu.motion;
        // The reference picture, its POC and its explicit weights, for each list used.
        let mut used = [None, None];
        let mut pictures = [None; 2];
        for (list, slot) in used.iter_mut().enumerate() {
            if !m.uses(list) {
                continue;
            }
            let i = m.ref_idx[list] as usize;
            let (reference, poc, lt) = *self.refs[list]
                .get(i)
                .ok_or(Error::Invalid("reference index outside the reference list"))?;
            let format = (
                *self.frame.widths(),
                self.ref_heights,
                *self.frame.bit_depth(),
            );
            if reference.format().is_some_and(|other| other != format) {
                return Err(Error::Invalid("reference picture of another format"));
            }
            if let Samples::Rows(picture) = reference {
                let place = self.publisher.as_ref().map(|p| p.place);
                // The block and what the filters read below it.
                let y = pu.y.wrapping_add_signed(self.y_offset) + pu.h + 3;
                let last = i64::from(y) + i64::from(m.mv[list][1] >> 2);
                picture.wait_for_line(
                    last.clamp(0, i64::from(self.ref_heights[0]) - 1) as u32,
                    place,
                )?;
            }
            let weight = match &self.weights[list] {
                Some(w) => Some(
                    w.get(i)
                        .ok_or(Error::Invalid("reference index outside the weight table"))?,
                ),
                None => None,
            };
            *slot = Some((reference, weight));
            pictures[list] = Some((poc, lt));
        }
        if used.iter().all(Option::is_none) {
            return Err(Error::Invalid("inter block without a reference list"));
        }
        let sub = self.sps.chroma_subsampling();
        let planes = if self.sps.chroma_array_type() == 0 {
            1
        } else {
            3
        };
        let (frame, scratch) = (&mut self.frame, &mut self.inter_scratch);
        let drawn = used
            .iter()
            .flatten()
            .all(|(reference, ..)| reference.format().is_some());
        for c in 0..planes {
            let narrow = frame.bit_depth()[usize::from(c > 0)] <= 12;
            let lines = (self.y_offset, self.first[c]);
            if narrow && drawn {
                Self::draw_plane(frame, lines, pu, c, sub, &used, &mut scratch.narrow);
            } else if narrow {
                Self::predict_plane(frame, lines, pu, c, sub, &used, &mut scratch.narrow);
            } else {
                Self::predict_plane(frame, lines, pu, c, sub, &used, &mut scratch.wide);
            }
        }
        if !self.pps.constrained_intra_pred_flag {
            self.mark_decoded(pu.x, pu.y, pu.w, pu.h);
        }
        // Prediction block edges, and the motion the deblocking filter compares.
        let info = &mut self.filter_info;
        let units = units_down_to(pu.y, self.sps, info.w4, info.w4 * info.h4) - info.first_moved;
        if info.motion.len() < units {
            if self.publisher.is_none() {
                // Row after row, the memory would double each time.
                let left = info.w4 * info.h4 - info.motion.len();
                info.motion.reserve_exact(left);
            }
            info.motion.resize(units, EdgeMotion::default());
        }
        let (x4, y4) = (pu.x as usize >> 2, pu.y as usize >> 2);
        let motion = EdgeMotion::new(m.mv, pictures);
        let end = ((pu.x + pu.w) as usize).div_ceil(4).min(info.w4);
        let y4_end = ((pu.y + pu.h) as usize).div_ceil(4).min(info.h4);
        for yy in y4..y4_end {
            let row = yy * info.w4;
            info.marks[row + x4] |= 4;
            // The filter only reads the units at the edges, and the next pictures one in four.
            let row = row - info.first_moved;
            let row = &mut info.motion[row + x4..row + end];
            if yy % 4 == 0 || yy == y4 || yy == y4_end - 1 {
                row.fill(motion);
            } else {
                row[0] = motion;
                row[row.len() - 1] = motion;
            }
        }
        for xx in x4..end {
            info.marks[y4 * info.w4 + xx] |= 8;
        }
        Ok(())
    }

    fn sink_transform_block(&mut self, tb: &TransformBlock<'_>) {
        if self.error.is_some() {
            return;
        }
        if self.act {
            self.act_block(tb);
            return;
        }
        let range = &self.pps.range_extension;
        let max = (1i32 << self.frame.bit_depth()[usize::from(tb.c_idx > 0)]) - 1;
        let square = tb.log2_size == 2
            && !(tb.inter || range.cross_component_prediction_enabled_flag)
            && max < 1 << 10;
        if !(square && self.square_block(tb, max)) {
            self.transform_block_impl(tb, None);
        }
    }

    fn sink_pcm(&mut self, cu_x: u32, cu_y: u32, log2_size: u8, samples: [&[u16]; 3]) {
        let Some(pcm) = self.sps.pcm else { return };
        let (sw, sh) = self.sps.chroma_subsampling();
        let size = 1u32 << log2_size;
        for (c, s) in samples.iter().enumerate() {
            if s.is_empty() {
                continue;
            }
            let (w, h, x0, y0) = if c == 0 {
                (size, size, cu_x, cu_y)
            } else {
                (size / sw, size / sh, cu_x / sw, cu_y / sh)
            };
            let (shift, stride) = if c == 0 {
                (
                    self.sps.bit_depth_luma - pcm.bit_depth_luma,
                    self.frame.widths()[0],
                )
            } else {
                (
                    self.sps.bit_depth_chroma - pcm.bit_depth_chroma,
                    self.frame.widths()[c],
                )
            };
            let y0 = y0 - self.first[c] as u32;
            let plane = self.frame.plane_mut(c);
            for y in 0..h {
                for x in 0..w {
                    plane[((y0 + y) * stride + x0 + x) as usize] =
                        F::Sample::from_u16_sample(s[(y * w + x) as usize] << shift);
                }
            }
        }
        self.mark_decoded(cu_x, cu_y, size, size);
    }

    #[doc(hidden)]
    pub fn set_qp_y(&mut self, x: u32, y: u32, size: u32, qp_y: i32) {
        let info = &mut self.filter_info;
        let x4 = x as usize >> 2;
        let x4_end = ((x + size) as usize).div_ceil(4).min(info.w4);
        let y4_end = ((y + size) as usize).div_ceil(4).min(info.h4);
        let qp = qp_y as i8;
        fill_units(
            &mut info.qp_y,
            info.w4,
            x4..x4_end,
            y as usize >> 2..y4_end,
            qp,
        );
    }

    fn sink_coding_unit(&mut self, cu: &CodingUnit) {
        let size = 1u32 << cu.log2_size;
        self.mark_edges(cu.x, cu.y, size, size);
        let intra = cu.intra;
        let no_filter = cu.transquant_bypass
            || (cu.pcm && self.sps.pcm.is_some_and(|p| p.loop_filter_disabled_flag));
        let slice = (self.filter_info.slices.len().max(1) - 1) as u16;
        let info = &mut self.filter_info;
        let x4 = cu.x as usize >> 2;
        let x4_end = ((cu.x + size) as usize).div_ceil(4).min(info.w4);
        let y4_end = ((cu.y + size) as usize).div_ceil(4).min(info.h4);
        let qp = cu.qp_y as i8;
        let (w4, columns, rows) = (info.w4, x4..x4_end, cu.y as usize >> 2..y4_end);
        fill_units(&mut info.qp_y, w4, columns.clone(), rows.clone(), qp);
        if !intra {
            each_unit(
                &mut info.marks,
                w4,
                columns.clone(),
                rows.clone(),
                |marks| *marks |= INTER,
            );
        }
        if no_filter {
            fill_units(&mut info.no_filter, w4, columns.clone(), rows.clone(), true);
        }
        if slice != 0 {
            fill_units(&mut info.slice, w4, columns, rows, slice);
        }
    }

    fn sink_prediction_unit(&mut self, pu: &PredictionUnit) {
        if self.error.is_none()
            && let Err(e) = self.predict_inter(pu)
        {
            self.error = Some(e);
        }
    }

    fn sink_sao(&mut self, ctb_x: u32, ctb_y: u32, params: &SaoParams) {
        self.filter_info.sao[(ctb_y * self.layout.width + ctb_x) as usize] = *params;
    }
}

impl Sink for Reconstructor<'_, Frame> {
    fn start_row(&mut self, ctb_y: u32) {
        self.grow((ctb_y + 1) * self.sps.ctb_size());
        self.wait_for_collocated(ctb_y);
    }

    fn row_of_ctbs(&mut self, ctb_y: u32) {
        if !self.follow {
            return;
        }
        let empty = RowFilters::U16(Default::default());
        if let RowFilters::U16(mut rows) = std::mem::replace(&mut self.row_filters, empty) {
            self.publish_row(ctb_y, &mut rows);
            self.row_filters = RowFilters::U16(rows);
        }
    }

    fn transform_block(&mut self, tb: &TransformBlock<'_>) {
        self.sink_transform_block(tb);
    }

    fn scaling(&self, tb: &TransformBlock<'_>) -> Option<Scaling<'_>> {
        self.sink_scaling(tb)
    }

    fn pcm(&mut self, cu_x: u32, cu_y: u32, log2_size: u8, samples: [&[u16]; 3]) {
        self.sink_pcm(cu_x, cu_y, log2_size, samples);
    }

    fn coding_unit(&mut self, cu: &CodingUnit) {
        self.sink_coding_unit(cu);
    }

    fn prediction_unit(&mut self, pu: &PredictionUnit) {
        self.sink_prediction_unit(pu);
    }

    fn sao(&mut self, ctb_x: u32, ctb_y: u32, params: &SaoParams) {
        self.sink_sao(ctb_x, ctb_y, params);
    }

    fn colour_transform(&mut self, on: bool) {
        self.act = on;
    }

    fn palette(&mut self, tb: &TransformBlock<'_>, samples: &PaletteSamples<'_>) {
        self.sink_palette(tb, samples);
    }
}

impl Sink for Reconstructor<'_, Frame8> {
    fn start_row(&mut self, ctb_y: u32) {
        self.grow((ctb_y + 1) * self.sps.ctb_size());
        self.wait_for_collocated(ctb_y);
    }

    fn row_of_ctbs(&mut self, ctb_y: u32) {
        if !self.follow {
            return;
        }
        let empty = RowFilters::U8(Default::default());
        if let RowFilters::U8(mut rows) = std::mem::replace(&mut self.row_filters, empty) {
            self.publish_row(ctb_y, &mut rows);
            self.row_filters = RowFilters::U8(rows);
        }
    }

    fn transform_block(&mut self, tb: &TransformBlock<'_>) {
        self.sink_transform_block(tb);
    }

    fn scaling(&self, tb: &TransformBlock<'_>) -> Option<Scaling<'_>> {
        self.sink_scaling(tb)
    }

    fn pcm(&mut self, cu_x: u32, cu_y: u32, log2_size: u8, samples: [&[u16]; 3]) {
        self.sink_pcm(cu_x, cu_y, log2_size, samples);
    }

    fn coding_unit(&mut self, cu: &CodingUnit) {
        self.sink_coding_unit(cu);
    }

    fn prediction_unit(&mut self, pu: &PredictionUnit) {
        self.sink_prediction_unit(pu);
    }

    fn sao(&mut self, ctb_x: u32, ctb_y: u32, params: &SaoParams) {
        self.sink_sao(ctb_x, ctb_y, params);
    }

    fn colour_transform(&mut self, on: bool) {
        self.act = on;
    }

    fn palette(&mut self, tb: &TransformBlock<'_>, samples: &PaletteSamples<'_>) {
        self.sink_palette(tb, samples);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn square_blocks_are_predicted_as_the_others() {
        const N: usize = 4;
        for seed in 0..50 {
            let plane: [u16; 144] = std::array::from_fn(|i| {
                ((seed + 1) * (i + 3) * 7919 % 997 % 97 * 1023 / 96) as u16
            });
            for sides in [(true, true), (true, false), (false, true), (false, false)] {
                let mut refs = [0i32; 4 * 32 + 1];
                near_references::<N, _, _>(&plane, 12, (2, 2), sides, Neighbours::ALL, &mut refs);
                for (mode, edges) in (0..=34).flat_map(|m| [(m, None), (m, Some(1023))]) {
                    let mut expected = [0i32; N * N];
                    match mode {
                        0 => {
                            let left = |y: usize| refs[2 * N - 1 - y];
                            let top = |x: usize| refs[2 * N + 1 + x];
                            expected = std::array::from_fn(|i| {
                                let (y, x) = (i / N, i % N);
                                let across = (N - 1 - x) as i32 * left(y) + (x as i32 + 1) * top(N);
                                let down = (N - 1 - y) as i32 * top(x) + (y as i32 + 1) * left(N);
                                (across + down + N as i32) >> 3
                            });
                        }
                        1 | 10 | 26 => {
                            copy_neighbours(N, mode, &refs, edges, |v| v, &mut expected, N);
                        }
                        _ => predict_angular::<N, i32>(&refs, mode, &mut expected),
                    }
                    let rows = predict_square(&plane, 12, (2, 2), sides, mode, edges);
                    let found: [i32; N * N] =
                        std::array::from_fn(|i| (rows[i / N] >> (16 * (i % N))) as i32 & 0xffff);
                    assert_eq!(found, expected, "mode {mode}, {sides:?}, {edges:?}");
                }
            }
        }
    }

    #[test]
    fn a_view_describes_the_cropped_picture() {
        let crop = CropWindow {
            x: [2, 1, 1],
            y: [2, 1, 1],
            widths: [12, 6, 6],
            heights: [10, 5, 5],
        };
        let (deep, light) = (
            Frame {
                bit_depth: [10, 9],
                chroma_format: 2,
                full_range: true,
                matrix_coeffs: 9,
                ..Default::default()
            },
            Frame8 {
                bit_depth: [8, 7],
                chroma_format: 3,
                matrix_coeffs: 6,
                ..Default::default()
            },
        );
        for (view, bit_depth, chroma_format, full_range, matrix_coeffs) in [
            (DecodedFrameView::U16(&deep, crop), [10, 9], 2, true, 9),
            (DecodedFrameView::U8(&light, crop), [8, 7], 3, false, 6),
        ] {
            assert_eq!((view.width(), view.height()), (12, 10));
            assert_eq!(view.bit_depth(), bit_depth);
            assert_eq!(view.chroma_format(), chroma_format);
            assert_eq!(view.full_range(), full_range);
            assert_eq!(view.matrix_coeffs(), matrix_coeffs);
        }
    }

    /// The parameter sets of a 4:2:0 picture of 64x48.
    fn small_sets() -> (Sps, Pps) {
        let sps = Sps::parse(&crate::params::tests::small_sps()).unwrap();
        let list = std::array::from_fn(|i| (i == 0).then(|| sps.clone()));
        let mut w = crate::testutil::BitWriter::default();
        w.ue(0).ue(0).bits(0, 7).ue(0).ue(0).se(0).bits(0, 3);
        w.se(0).se(0).bits(0, 6 + 4).ue(0).bits(0, 2);
        (sps, Pps::parse(&w.finish(), &list).unwrap())
    }

    /// The transforms of x86-64, tested everywhere, give those of the other processors.
    #[test]
    fn transforms_by_pairs_are_the_same() {
        fn check<const N: usize>(seed: &mut u64)
        where
            IdctDispatch: Idct4Col<N>,
        {
            let mut random = || {
                *seed = seed.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
                (*seed >> 48) as i16
            };
            for (rows, cols) in (1..=N).flat_map(|r| (1..=N).map(move |c| (r, c))) {
                // Small values, any value, or the largest of both signs.
                for kind in 0..3 {
                    // What is outside the rectangle is not zero, but for the columns up to the
                    // next multiple of four.
                    let mut b = vec![i32::MAX; N * N];
                    for row in b.chunks_exact_mut(N).take(rows) {
                        row[..cols.next_multiple_of(4)].fill(0);
                        row[..cols].fill_with(|| match kind {
                            0 => i32::from(random() >> 6),
                            1 => random().into(),
                            _ if random() < 0 => -32768,
                            _ => 32767,
                        });
                    }
                    let (mut g, mut expected, mut out) =
                        (vec![0; N * N], vec![0; N * N], vec![0; N * N]);
                    for bd_shift in [12, 11, 10] {
                        inverse_2d_dct_x4::<N, _>(&b, &mut g, rows, cols, bd_shift, &mut expected);
                        pairs::inverse_2d::<N, _>(&b, rows, cols, bd_shift, &mut out);
                        assert!(out == expected, "{N}: {rows}x{cols}, kind {kind}");
                        let mut out = vec![0i16; N * N];
                        pairs::inverse_2d::<N, _>(&b, rows, cols, bd_shift, &mut out);
                        let expected = expected.iter().map(|&v: &i32| i16::new(v));
                        assert!(
                            out.into_iter().eq(expected),
                            "{N}: {rows}x{cols}, kind {kind}"
                        );
                    }
                }
            }
        }
        let mut seed = 1;
        check::<8>(&mut seed);
        check::<16>(&mut seed);
        check::<32>(&mut seed);
    }

    /// §8.4.4.2.2: with constrained intra prediction, any neighbour of a block may be missing,
    /// without it those of a whole block. All the cases of the 8×8 block at (8, 8) and of its
    /// chroma, which has the same neighbours.
    #[test]
    fn missing_reference_samples_take_the_value_before_them() {
        let (sps, mut pps) = small_sets();
        for constrained in [false, true] {
            pps.constrained_intra_pred_flag = constrained;
            check_missing_reference_samples(&sps, &pps);
        }
    }

    fn check_missing_reference_samples(sps: &Sps, pps: &Pps) {
        let mut recon = Reconstructor::new(sps, pps);
        for (c, stride) in [(0, 64), (1, 32)] {
            for (i, sample) in recon.frame.plane_mut(c).iter_mut().enumerate() {
                *sample = (i / stride * 64 + i % stride) as u16;
            }
        }
        // The 4×4 luma blocks around it, from the bottom left to the top right.
        let left = [20, 16, 12, 8, 4].map(|y| (4, y));
        let top = [8, 12, 16, 20].map(|x| (x, 4));
        // The two of each 8×8 block, but for the corner.
        let whole = |present: u32| {
            [0, 2, 5, 7]
                .iter()
                .all(|i| [0, 3].contains(&(present >> i & 3)))
        };
        let cases = (0..1 << 9).filter(|&p| pps.constrained_intra_pred_flag || whole(p));
        for present in cases {
            for (i, &(x, y)) in left.iter().chain(&top).enumerate() {
                recon.set_reconstructed(x, y, 4, 4, present >> i & 1 != 0);
            }
            for (c, n) in [(0, 8), (1, 4)] {
                let samples = 4 * n / 8; // of this component along a 4×4 luma block
                let value = |i: usize| {
                    let (x, y, block) = match i.checked_sub(2 * n + 1) {
                        Some(x) => (n + x, n - 1, 5 + x / samples),
                        None => (n - 1, 3 * n - 1 - i, i / samples),
                    };
                    (present >> block & 1 != 0).then_some((y * 64 + x) as i32)
                };
                let mut last = (0..=4 * n).find_map(value).unwrap_or(128);
                let expected: Vec<i32> = (0..=4 * n)
                    .map(|i| {
                        last = value(i).unwrap_or(last);
                        last
                    })
                    .collect();
                let mut refs = [0; 4 * 32 + 1];
                recon.reference_samples_into(c, n as u32, n as u32, n, Neighbours::ALL, &mut refs);
                assert_eq!(refs[..=4 * n], expected, "plane {c}, blocks {present:09b}");
            }
        }
    }

    /// With constrained intra prediction, every unit around a block counts: one inter block is
    /// enough for a side not to be there as a whole.
    #[test]
    fn one_missing_unit_is_seen_on_every_side() {
        let (sps, mut pps) = small_sets();
        pps.constrained_intra_pred_flag = true;
        let mut recon = Reconstructor::new(&sps, &pps);
        for (n, at) in [(4, (4, 4)), (8, (8, 8)), (16, (16, 16)), (16, (32, 16))] {
            let (x, y) = (at.0 as u32, at.1 as u32);
            let units = 2 * n as u32 / 4;
            let top = (0..units).map(|k| (x + 4 * k, y - 4));
            let left = (0..units).map(|k| (x - 4, y + 4 * k));
            let around: Vec<_> = top.chain(left).chain([(x - 4, y - 4)]).collect();
            for (i, &(xm, ym)) in around.iter().enumerate() {
                for present in [false, true] {
                    for &(xn, yn) in &around {
                        recon.set_reconstructed(xn, yn, 4, 4, present);
                    }
                    recon.set_reconstructed(xm, ym, 4, 4, !present);
                    let sides = recon.near_sides(n, (64, 48), at, (1, 1), Neighbours::ALL);
                    // Those after the first half of a side, which may also be missing together.
                    let after = i < 2 * units as usize && i as u32 % units >= units / 2;
                    let alone = after && units == 2;
                    let want =
                        (present && alone).then_some((i as u32 >= units, (i as u32) < units));
                    assert_eq!(sides, want, "{n}×{n} at {at:?}, {present} but ({xm}, {ym})");
                }
            }
        }
    }

    /// The decoding order of the blocks tells which neighbours are there, as marks on those decoded
    /// do.
    #[test]
    fn decoding_order_tells_the_neighbours() {
        let (mut sps, pps) = small_sets();
        for (log2_ctb, (sw, sh)) in [4, 5, 6].into_iter().flat_map(|l| {
            let formats = [(1, 1), (2, 1), (2, 2)];
            formats.map(|format| (l, format))
        }) {
            sps.log2_ctb_size = log2_ctb;
            let mut marked = Reconstructor::new(&sps, &pps);
            let mut ordered = Reconstructor::new(&sps, &pps);
            ordered.set_in_order();
            assert!(ordered.in_order);
            let ctb = 1u32 << log2_ctb;
            let (w, h) = (64 / sw as usize, 48 / sh as usize);
            for (cy, cx) in (0..48 / ctb.min(48)).flat_map(|y| (0..64 / ctb).map(move |x| (y, x))) {
                for z in 0..(ctb * ctb / 16) {
                    let bits = |z: u32| (0..4).fold(0, |v, i| v | (z >> (2 * i) & 1) << i);
                    let (x, y) = (cx * ctb + 4 * bits(z), cy * ctb + 4 * bits(z >> 1));
                    if y >= 48 {
                        continue;
                    }
                    for n in [4, 8, 16, 32] {
                        // The luma area of a block of this component.
                        let (xc, yc) = (x / sw, y / sh);
                        if (xc % n, yc % n) != (0, 0) || xc == 0 || yc == 0 || n * sw > ctb {
                            continue;
                        }
                        let at = (xc as usize, yc as usize);
                        if at.0 + n as usize > w || at.1 + n as usize > h {
                            continue;
                        }
                        let sides = |recon: &Reconstructor<'_, Frame>| {
                            let sub = (sw as usize, sh as usize);
                            recon.near_sides(n as usize, (w, h), at, sub, Neighbours::ALL)
                        };
                        assert_eq!(sides(&ordered), sides(&marked), "{log2_ctb} {n} {x} {y}");
                    }
                    for (xn, yn) in (0..12).flat_map(|yn| (0..16).map(move |xn| (4 * xn, 4 * yn))) {
                        let [a, b] = [&ordered, &marked].map(|r| r.available(x, y, xn, yn));
                        assert_eq!(a, b, "{log2_ctb}: ({x}, {y}) reads ({xn}, {yn})");
                    }
                    marked.mark_decoded(x, y, 4, 4);
                }
            }
        }
    }

    /// With implicit RDPCM, blocks without transform lose the edge filter of the horizontal and
    /// vertical modes, not that of the DC mode.
    #[test]
    fn implicit_rdpcm_keeps_the_dc_filter() {
        let (mut sps, pps) = small_sets();
        sps.range_extension.implicit_rdpcm_enabled_flag = true;
        let recon = Reconstructor::new(&sps, &pps);
        // The left column is 60 but 20 next to the block's first row, the top row is 100.
        let mut refs = [0; 4 * 32 + 1];
        refs[..8].fill(60);
        refs[7] = 20;
        refs[8] = 60;
        refs[9..17].fill(100);
        let first_pixels = |mode, bypass| {
            let mut pred = [0; 16];
            recon.predict_with(0, 4, mode, bypass, &refs, &mut [0; 4 * 32 + 1], &mut pred);
            [pred[0], pred[1], pred[4], pred[5]]
        };
        for bypass in [false, true] {
            // DC = (20 + 3 * 60 + 4 * 100 + 4) >> 3.
            assert_eq!(first_pixels(1, bypass), [68, 81, 71, 75]);
        }
        assert_eq!(first_pixels(10, false), [40, 40, 60, 60]);
        assert_eq!(first_pixels(10, true), [20, 20, 60, 60]);
        assert_eq!(first_pixels(26, false), [80, 100, 100, 100]);
        assert_eq!(first_pixels(26, true), [100; 4]);
    }

    /// The scaling lists of a PPS count only if its SPS turns scaling on, as in the reference
    /// software.
    #[test]
    fn pps_scaling_lists_need_those_of_the_sps() {
        let mut sps = Sps::parse(&crate::params::tests::small_sps()).unwrap();
        let list = std::array::from_fn(|i| (i == 0).then(|| sps.clone()));
        let mut w = crate::testutil::BitWriter::default();
        w.ue(0).ue(0).bits(0, 7).ue(0).ue(0).se(0).bits(0, 3);
        w.se(0).se(0).bits(0, 6 + 4).ue(0).bits(0, 2);
        let mut pps = Pps::parse(&w.finish(), &list).unwrap();
        let mut steep = ScalingList::default_lists();
        steep.lists[0][0] = vec![99; 16];
        let first = |sps: &_, pps: &_| Reconstructor::new(sps, pps).factors.first().copied();
        assert_eq!(first(&sps, &pps), None);
        pps.scaling_list = Some(steep);
        assert_eq!(first(&sps, &pps), None);
        sps.scaling_list = Some(ScalingList::default_lists());
        assert_eq!(first(&sps, &pps), Some(99));
        pps.scaling_list = None;
        assert_eq!(first(&sps, &pps), Some(16));
    }

    /// The precomputed factors are those of §8.6.4.1, found through the diagonal scan.
    #[test]
    fn scaling_factors_match_specification() {
        let list = ScalingList {
            lists: std::array::from_fn(|s| {
                std::array::from_fn(|m| {
                    let len = if s == 0 { 16 } else { 64 };
                    (0..len).map(|i| (1 + i + 7 * m + 31 * s) as u8).collect()
                })
            }),
            dc: [
                [201, 202, 203, 204, 205, 206],
                [211, 212, 213, 214, 215, 216],
            ],
        };
        let mut factors = Vec::new();
        scaling_factors(&list, &mut factors);
        for size_id in 0..4 {
            let n = 4usize << size_id;
            let (side, ratio) = if size_id == 0 { (4, 1) } else { (8, n / 8) };
            for m in 0..6 {
                let block = &factors[factors_start(n, m)..][..n * n];
                // Up-right diagonal scan: each diagonal starts at the bottom left.
                let mut i = 0;
                for d in 0..2 * side - 1 {
                    for x in (0..side).filter(|x| d >= *x && d - x < side) {
                        let want = list.lists[size_id][m][i];
                        i += 1;
                        for (dy, dx) in (0..ratio * ratio).map(|k| (k / ratio, k % ratio)) {
                            let (px, py) = (x * ratio + dx, (d - x) * ratio + dy);
                            let want = if size_id >= 2 && px + py == 0 {
                                list.dc[size_id - 2][m]
                            } else {
                                want
                            };
                            assert_eq!(block[py * n + px], want, "{n} {m} {px} {py}");
                        }
                    }
                }
            }
        }
    }

    /// §8.6.4.1 with the largest factors and with none, and levels on both sides of what fits in 32
    /// bits, on blocks whose residual shows the scaled value: 4×4 without transform, and DC only.
    #[test]
    fn scaling_does_not_overflow() {
        let (mut sps, pps) = small_sets();
        let (mut out, mut d, mut g_buf) = ([0; 1024], [0; 1024], [0; 1024]);
        let mut coeffs = [0; 1024];
        for (bit_depth, factor) in (8..=16u8).flat_map(|b| [(b, 255), (b, 16)]) {
            // 16 everywhere is no matrix.
            sps.scaling_list = (factor != 16).then(|| ScalingList {
                lists: std::array::from_fn(|_| std::array::from_fn(|_| vec![255; 64])),
                dc: [[255; 6]; 2],
            });
            sps.bit_depth_luma = bit_depth;
            let recon = Reconstructor::new(&sps, &pps);
            let depth = i32::from(bit_depth);
            for (log2_size, transform_skip) in [(2, true), (2, false), (3, false), (5, false)] {
                for qp_y in -6 * (depth - 8)..=51 {
                    let qp = qp_y + 6 * (depth - 8);
                    let scale = [40i64, 45, 51, 57, 64, 72][qp as usize % 6] << (qp / 6);
                    let bd_shift = depth + i32::from(log2_size) - 5;
                    // The last level whose product holds in 32 bits, and the next ones.
                    let last = (i64::from(i32::MAX) / (factor * scale)).min(32766) as i32;
                    let edge = [last, last + 1, -last, -last - 1];
                    let powers = (0..16).flat_map(|k| [(1 << k) - 1, -(1 << k) + 1, -(1 << k)]);
                    for level in powers.chain(edge) {
                        coeffs[0] = level;
                        let tb = TransformBlock {
                            c_idx: 0,
                            x: 0,
                            y: 0,
                            log2_size,
                            intra_mode: 1,
                            coeffs: Some(&coeffs),
                            scaled: false,
                            coeff_bounds: (1, 1),
                            transform_skip,
                            transquant_bypass: false,
                            explicit_rdpcm: None,
                            inter: true,
                            qp_y,
                            cu_qp_offset: 0,
                            res_scale_val: 0,
                        };
                        recon.residual(&tb, &coeffs, &mut out, &mut d, &mut g_buf);
                        assert_eq!(d[1], 0, "a level of 0 next to {level}");
                        let scaled = i64::from(level) * factor * scale + (1 << (bd_shift - 1));
                        let scaled = (scaled >> bd_shift).clamp(-32768, 32767);
                        let before_shift = if transform_skip {
                            scaled << 7
                        } else {
                            64 * ((64 * scaled + 64) >> 7)
                        };
                        let want = (before_shift + (1 << (19 - depth))) >> (20 - depth);
                        assert_eq!(
                            i64::from(out[0]),
                            want,
                            "{bit_depth} bits, size {log2_size}, QP {qp_y}, level {level}"
                        );
                    }
                }
            }
        }
    }

    /// Band offsets of 16-bit samples, up to the largest and smallest sample (§8.7.3.2).
    #[test]
    fn bands_of_wide_samples_stay_in_range() {
        for bit_depth in 9..=16u8 {
            let max = (1i32 << bit_depth) - 1;
            for (band, offsets) in [(29, [-7, 7, 7, -7]), (30, [7, 7, -7, 7])] {
                let samples: Vec<u16> = (0..=max as u16).collect();
                let mut out = samples.clone();
                u16::sao_bands(&mut out, band, offsets, bit_depth);
                for (&v, &got) in samples.iter().zip(&out) {
                    let k = ((v >> (bit_depth - 5)) as u8).wrapping_sub(band) & 31;
                    let offset = offsets.get(usize::from(k)).map_or(0, |&o| i32::from(o));
                    let want = (i32::from(v) + offset).clamp(0, max);
                    assert_eq!(i32::from(got), want, "{bit_depth} bits, sample {v}");
                }
            }
        }
    }

    /// The partial butterfly gives exactly the matrix product, for every size and number of
    /// non-zero inputs, including the 16-bit extremes.
    #[test]
    fn butterfly_matches_matrix_product() {
        fn check<const N: usize>(m: &[[i32; N]; N]) {
            let mut seed = 0x9e37_79b9_u32;
            let mut next = || {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed
            };
            for round in 0..2000 {
                let mut src = [0i32; N];
                for v in &mut src {
                    *v = match round % 4 {
                        0 => i32::from(next() as i16),
                        1 => [-32768, 32767, 0][(next() % 3) as usize],
                        2 => (next() % 9) as i32 - 4,
                        _ => {
                            if next() % 4 == 0 {
                                i32::from(next() as i16)
                            } else {
                                0
                            }
                        }
                    };
                }
                for terms in 0..=N {
                    assert_eq!(
                        idct_1d::<N>(&src, terms),
                        reference_transform_1d::<N>(m, &src, terms),
                        "N = {N}, terms = {terms}"
                    );
                }
            }
        }
        check::<4>(&DCT4);
        check::<8>(&DCT8);
        check::<16>(&DCT16);
        check::<32>(&DCT32);
    }

    #[test]
    fn fast_dst4_and_unzeroed_scratch_match_matrix_product() {
        let mut seed = 0x517c_c1b7_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for _ in 0..2000 {
            let src: [i32; 4] = core::array::from_fn(|_| i32::from(next() as i16));
            for terms in 0..=4 {
                assert_eq!(
                    idst4(&src, terms),
                    reference_transform_1d::<4>(&DST4, &src, terms)
                );
            }
        }
        let d: Vec<i32> = (0..64).map(|_| i32::from(next() as i16)).collect();
        let mut zero_g = vec![0i32; 64];
        let mut dirty_g = vec![0x1234_5678_i32; 64];
        let mut out_clean = vec![0i32; 64];
        let mut out_dirty = vec![0i32; 64];
        inverse_2d::<8, true, _>(&DCT8, &d, &mut zero_g, 3, 5, 12, &mut out_clean);
        inverse_2d::<8, true, _>(&DCT8, &d, &mut dirty_g, 3, 5, 12, &mut out_dirty);
        assert_eq!(out_clean, out_dirty);
    }

    /// The transforms may read zeros up to the next multiple of four columns.
    fn padded<const N: usize>(levels: &[i32], cols: usize) -> Vec<i32> {
        let mut d = levels.to_vec();
        for row in d.chunks_exact_mut(N) {
            row[cols..cols.next_multiple_of(4)].fill(0);
        }
        d
    }

    #[test]
    fn vectorized_inverse_2d_matches_scalar_reference() {
        fn ref_2d<const N: usize>(
            m: &[[i32; N]; N],
            d: &[i32],
            rows: usize,
            cols: usize,
            bd_shift: i32,
        ) -> Vec<i32> {
            let mut g = vec![0i32; N * N];
            let mut col = [0i32; N];
            for x in 0..cols {
                for j in 0..rows {
                    col[j] = d[j * N + x];
                }
                let e = reference_transform_1d::<N>(m, &col, rows);
                for y in 0..N {
                    g[y * N + x] = ((e[y] + 64) >> 7).clamp(-32768, 32767);
                }
            }
            let rnd = 1 << (bd_shift - 1);
            let mut out = vec![0i32; N * N];
            for (grow, o) in g.chunks_exact(N).zip(out.chunks_exact_mut(N)) {
                let r = reference_transform_1d::<N>(m, grow.try_into().unwrap(), cols);
                for (dst, &val) in o.iter_mut().zip(&r) {
                    *dst = (val + rnd) >> bd_shift;
                }
            }
            out
        }
        fn check<const N: usize, const FLAT: bool>(m: &[[i32; N]; N], shapes: &[(usize, usize)]) {
            let mut seed = 0x243f_6a88_u32;
            let mut next = || {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed
            };
            let mut g = vec![0x7777_7777_i32; N * N];
            let mut out = vec![0i32; N * N];
            let levels: Vec<i32> = (0..N * N).map(|_| i32::from(next() as i16)).collect();
            for &(rows, cols) in shapes {
                let d = padded::<N>(&levels, cols);
                inverse_2d::<N, FLAT, _>(m, &d, &mut g, rows, cols, 12, &mut out);
                let expected = ref_2d::<N>(m, &d, rows, cols, 12);
                assert_eq!(out, expected, "N={N} FLAT={FLAT} rows={rows} cols={cols}");
            }
        }
        check::<4, false>(&DST4, &[(1, 1), (1, 3), (3, 1), (2, 4), (4, 3), (4, 4)]);
        check::<4, true>(&DCT4, &[(1, 1), (1, 4), (4, 1), (2, 3), (3, 4), (4, 4)]);
        check::<8, true>(&DCT8, &[(1, 1), (1, 7), (7, 1), (3, 5), (4, 8), (8, 8)]);
        check::<16, true>(
            &DCT16,
            &[(1, 1), (1, 9), (9, 1), (5, 7), (12, 13), (16, 16)],
        );
        check::<32, true>(
            &DCT32,
            &[(1, 1), (1, 17), (17, 1), (5, 9), (16, 25), (32, 32)],
        );
    }

    use crate::scan::{ScanType, scan_order};

    #[test]
    fn diagonal_index_matches_scan_order() {
        for (log2, table) in [(2u8, &DIAGONAL_INDEX_4[..]), (3, &DIAGONAL_INDEX_8[..])] {
            let n = 1usize << log2;
            for (i, &(x, y)) in scan_order(log2, ScanType::Diagonal).iter().enumerate() {
                assert_eq!(usize::from(table[usize::from(y) * n + usize::from(x)]), i);
            }
        }
    }

    #[test]
    fn extended_inverse_2d_matches_standard_and_widens_dynamic_range() {
        fn check_parity<const N: usize, const FLAT: bool>(
            m: &[[i32; N]; N],
            shapes: &[(usize, usize)],
        ) {
            let mut seed = 0x1357_9bdf_u32;
            let mut next = || {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed
            };
            let mut g_std = vec![0i32; N * N];
            let mut g_ext = vec![0i32; N * N];
            let mut out_std = vec![0i32; N * N];
            let mut out_ext = vec![0i32; N * N];
            let levels: Vec<i32> = (0..N * N).map(|_| i32::from(next() as i16)).collect();
            for &(rows, cols) in shapes {
                let d = padded::<N>(&levels, cols);
                inverse_2d::<N, FLAT, _>(m, &d, &mut g_std, rows, cols, 11, &mut out_std);
                inverse_2d_extended::<N, FLAT>(
                    &d,
                    &mut g_ext,
                    rows,
                    cols,
                    11,
                    -32768,
                    32767,
                    &mut out_ext,
                );
                assert_eq!(
                    out_ext, out_std,
                    "N={N} FLAT={FLAT} rows={rows} cols={cols}"
                );
            }
        }
        check_parity::<4, false>(&DST4, &[(1, 1), (2, 4), (4, 4)]);
        check_parity::<4, true>(&DCT4, &[(1, 1), (1, 4), (4, 4)]);
        check_parity::<8, true>(&DCT8, &[(1, 1), (3, 5), (8, 8)]);
        check_parity::<16, true>(&DCT16, &[(5, 7), (16, 16)]);
        check_parity::<32, true>(&DCT32, &[(8, 12), (32, 32)]);

        // Extended dynamic range (`|d| > 32767`) does not clip to 16-bit intermediates or overflow i32.
        let mut d = vec![0i32; 16];
        d[0] = 200_000;
        let mut g = vec![0i32; 16];
        let mut out = vec![0i32; 16];
        // For 16-bit extended precision: log2_tr = 22 -> coeff range [-2^22, 2^22 - 1], bd_shift2 = 11.
        // DC = 200_000 -> col pass: (64 * 200_000 + 64) >> 7 = 100_000 (not clipped to 32767!),
        // row pass: (64 * 100_000 + 1024) >> 11 = 3125.
        inverse_2d_extended::<4, true>(
            &d,
            &mut g,
            1,
            1,
            11,
            -(1i64 << 22),
            (1i64 << 22) - 1,
            &mut out,
        );
        assert_eq!(out, vec![3125; 16]);
    }

    /// A 4:2:0 IDR picture of `side` by `side` flat PCM coding tree units of 16x16, a little apart,
    /// whose slices are not filtered across their borders: smoothed by the deblocking filter, or by
    /// the edge offset of SAO of class `sao`. `segments` gives, for each slice segment, its number
    /// of coding tree units, and whether it depends on the one before. Returns its SPS too.
    fn picture_in_segments(
        side: u32,
        sao: Option<u32>,
        segments: &[(u32, bool)],
    ) -> (Vec<u8>, Sps) {
        use crate::contexts::{Contexts, ctx};
        use crate::testutil::{BitWriter, CabacWriter};

        let mut sps = BitWriter::default();
        sps.bits(0, 4).bits(0, 3).bit(true);
        crate::params::tests::ptl(&mut sps);
        sps.ue(0).ue(1).ue(16 * side).ue(16 * side); // 4:2:0
        sps.bit(false).ue(0).ue(0).ue(0); // no crop, 8 bits
        sps.bit(true).ue(0).ue(0).ue(0);
        sps.ue(1).ue(0).ue(0).ue(2).ue(0).ue(0); // CB 16, TB 4..16
        sps.bit(false).bit(false).bit(sao.is_some()); // scaling, amp, sao
        sps.bit(true).bits(7, 4).bits(7, 4).ue(1).ue(0).bit(false); // PCM, 8 bits, 16x16, filtered
        sps.ue(0)
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(false)
            .bit(false);
        let mut pps = BitWriter::default();
        pps.ue(0).ue(0).bit(true).bit(false).bits(0, 3); // dependent slice segments
        pps.bit(false).bit(false).ue(0).ue(0).se(11); // QP 37
        pps.bit(false).bit(false).bit(false).se(0).se(0);
        pps.bit(false).bit(false).bit(false).bit(false);
        pps.bit(false).bit(false); // no tiles, no wavefront
        pps.bit(true); // the slices choose whether they are filtered across
        pps.bit(true).bit(false).bit(sao.is_some()); // deblocking, unless SAO is under test
        if sao.is_none() {
            pps.se(0).se(0);
        }
        pps.bit(false).bit(false).ue(0).bit(false).bit(false);

        let sps = sps.finish();
        let mut stream = Vec::new();
        let mut unit = |unit_type: u8, payload: &[u8]| {
            stream.extend_from_slice(&[0, 0, 1, unit_type << 1, 1]);
            let mut zeros = 0;
            for &b in payload {
                if zeros >= 2 && b <= 3 {
                    stream.push(3);
                    zeros = 0;
                }
                stream.push(b);
                zeros = if b == 0 { zeros + 1 } else { 0 };
            }
        };
        unit(33, &sps);
        unit(34, &pps.finish());

        let mut contexts = Contexts::new(37);
        let (mut address, mut slice_address) = (0, 0);
        for &(count, dependent) in segments {
            let mut header = BitWriter::default();
            header.bit(address == 0).bit(false).ue(0);
            if address > 0 {
                header.bit(dependent).bits(address, (side * side).ilog2());
            }
            if !dependent {
                (slice_address, contexts) = (address, Contexts::new(37));
                header.ue(2); // I slice
                if sao.is_some() {
                    header.bit(true).bit(true);
                }
                header.se(0).bit(false); // not filtered across its borders
            }
            let mut data = header.finish();
            let mut cabac = CabacWriter::new();
            for n in 0..count {
                let ctb = address + n;
                if let Some(class) = sao {
                    if ctb % side > 0 && ctb > slice_address {
                        cabac.bin(&mut contexts[ctx::SAO_MERGE_FLAG], false);
                    }
                    if ctb >= slice_address + side {
                        cabac.bin(&mut contexts[ctx::SAO_MERGE_FLAG], false);
                    }
                    for c in 0..3 {
                        if c < 2 {
                            cabac.bin(&mut contexts[ctx::SAO_TYPE_IDX], true);
                            cabac.bypass(1, 1); // edge offset
                        }
                        cabac.bypass(0b110_110_110_110, 12); // four offsets of 2
                        if c < 2 {
                            cabac.bypass(class, 2);
                        }
                    }
                }
                cabac.bin(&mut contexts[ctx::PART_MODE], true); // 2Nx2N
                let level = [100, 106, 112, 104][(ctb / side % 2 * 2 + ctb % 2) as usize];
                data.extend(cabac.stop(&[level; 16 * 16 * 3 / 2])); // pcm_flag
                cabac = CabacWriter::new();
                if n + 1 < count {
                    cabac.go_on();
                }
            }
            data.extend(cabac.stop(&[]));
            unit(19, &data);
            address += count;
        }
        assert_eq!(address, side * side);
        (stream, Sps::parse(&sps).unwrap())
    }

    /// Dependent slice segments belong to the slice before them: the filters see no border there,
    /// in a small picture, and in one large enough for four threads.
    #[test]
    fn dependent_segments_are_not_slice_borders() {
        for (side, threads) in [(2, 1), (64, 4)] {
            for sao in [None, Some(0), Some(1), Some(2), Some(3)] {
                let decode = |segments: &[(u32, bool)]| {
                    let (data, sps) = picture_in_segments(side, sao, segments);
                    assert_eq!(
                        crate::decoder::picture_threads(&sps, threads).max(1),
                        threads
                    );
                    let [one, many] = [1, threads].map(|threads| {
                        let options = crate::DecodeOptions::new().with_max_threads(threads);
                        crate::decoder::decode_picture(&data, options).unwrap()
                    });
                    assert!(one == many, "SAO {sao:?}: {threads} threads differ");
                    one
                };
                // Three cuts, in the middle of rows where there are enough columns.
                let quarter = side * side / 4 + side / 2 - 1;
                let rest = side * side - 3 * quarter;
                let whole = decode(&[(side * side, false)]);
                let split = [(quarter, true), (quarter, true), (rest, true)];
                let split = decode(&[&[(quarter, false)], &split[..]].concat());
                assert!(
                    split == whole,
                    "{side}, SAO {sao:?}: a border inside the slice"
                );
                // Slices of their own do have borders, also with dependent segments in them.
                let slices = decode(&[(quarter, false), (side * side - quarter, false)]);
                assert!(
                    slices != whole,
                    "{side}, SAO {sao:?}: no border between slices"
                );
                let split = [
                    (quarter, false),
                    (quarter, false),
                    (quarter, true),
                    (rest, true),
                ];
                let split = decode(&split);
                assert!(
                    split == slices,
                    "{side}, SAO {sao:?}: a border inside two slices"
                );
            }
        }
    }
}
