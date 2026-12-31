//! Stands in for `heifer-hevc-dec` without the `heic` feature: the same picture types, which the
//! other codecs use too, and a decoder that only returns an error.

use heifer_isobmff::boxes::HevcConfig;
use heifer_isobmff::{HeifFile, ItemId};

/// The only error: there is no HEVC decoder.
pub struct Error;

impl From<Error> for crate::Error {
    fn from(_: Error) -> Self {
        Self::Unsupported("HEIC decoding requires the `heic` feature".into())
    }
}

#[derive(Debug, Clone, Default)]
pub struct Picture<T> {
    pub widths: [u32; 3],
    pub heights: [u32; 3],
    pub planes: [Vec<T>; 3],
    pub bit_depth: [u8; 2],
    pub chroma_format: u8,
    pub full_range: bool,
    pub matrix_coeffs: u8,
}

pub type Frame = Picture<u16>;
pub type Frame8 = Picture<u8>;

impl<T> Picture<T> {
    pub fn full_window(&self) -> CropWindow {
        CropWindow::full(self.widths, self.heights)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CropWindow {
    pub x: [u32; 3],
    pub y: [u32; 3],
    pub widths: [u32; 3],
    pub heights: [u32; 3],
}

impl CropWindow {
    pub fn full(widths: [u32; 3], heights: [u32; 3]) -> Self {
        Self {
            x: [0; 3],
            y: [0; 3],
            widths,
            heights,
        }
    }
}

/// `U8` only comes from the HEVC decoder.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // The shared code matches on both variants.
pub enum DecodedFrameView<'a> {
    U8(&'a Frame8, CropWindow),
    U16(&'a Frame, CropWindow),
}

/// Reads a field that both kinds of pictures have.
macro_rules! field {
    ($view:expr, $field:ident) => {
        match *$view {
            DecodedFrameView::U8(f, _) => f.$field,
            DecodedFrameView::U16(f, _) => f.$field,
        }
    };
}

impl DecodedFrameView<'_> {
    pub fn crop(&self) -> CropWindow {
        match *self {
            Self::U8(_, crop) | Self::U16(_, crop) => crop,
        }
    }
    pub fn width(&self) -> u32 {
        self.crop().widths[0]
    }
    pub fn height(&self) -> u32 {
        self.crop().heights[0]
    }
    pub fn bit_depth(&self) -> [u8; 2] {
        field!(self, bit_depth)
    }
    pub fn chroma_format(&self) -> u8 {
        field!(self, chroma_format)
    }
    pub fn full_range(&self) -> bool {
        field!(self, full_range)
    }
    pub fn matrix_coeffs(&self) -> u8 {
        field!(self, matrix_coeffs)
    }
}

#[derive(Clone, Copy, Default)]
pub struct DecodeOptions {
    pub max_pixels: u64,
}

impl DecodeOptions {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_max_pixels(self, max_pixels: u64) -> Self {
        Self { max_pixels }
    }
    pub fn with_max_threads(self, _max_threads: usize) -> Self {
        self
    }
}

#[derive(Default)]
pub struct DecodeWorkspace {}

impl DecodeWorkspace {
    pub fn set_cancel(&mut self, _flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {}
}

pub fn decode_units_view_into<'w>(
    _units: Vec<&[u8]>,
    _options: DecodeOptions,
    _workspace: &'w mut DecodeWorkspace,
) -> Result<(DecodedFrameView<'w>, ()), Error> {
    Err(Error)
}

pub type TakeRows<'t> = dyn FnMut(&DecodedFrameView<'_>, u32) -> bool + Send + Sync + 't;

pub fn decode_units_by_rows(
    _sets: Option<&()>,
    _units: Vec<&[u8]>,
    _options: DecodeOptions,
    _workspace: &mut DecodeWorkspace,
    _rows: &mut TakeRows<'_>,
) -> Result<(), Error> {
    Err(Error)
}

/// Only HEVC has SEI messages to unescape.
pub fn unescape_rbsp(_data: &[u8]) -> Vec<u8> {
    Vec::new()
}

pub struct SequenceDecoder;

impl SequenceDecoder {
    pub fn new(_options: DecodeOptions) -> Self {
        Self
    }
    pub fn set_cancel(&mut self, _flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {}
    pub fn add_parameter_sets(&mut self, _stream: &[u8]) -> Result<(), Error> {
        Err(Error)
    }
    pub fn decode(&mut self, _stream: &[u8]) -> Result<Frame, Error> {
        Err(Error)
    }
    pub fn decode_ahead(&mut self, _stream: &[u8]) -> bool {
        false
    }
    pub fn pictures_ahead(&self) -> usize {
        0
    }
}

pub fn layers_of(_track: &heifer_isobmff::track::Track) -> crate::sequence::Layers {
    Default::default()
}

pub fn decode_sample(
    _decoder: &mut SequenceDecoder,
    _stream: &[u8],
    _views: bool,
) -> Result<Option<crate::sequence::Pictures>, Error> {
    Err(Error)
}

pub fn decode_error(e: Error, _index: usize) -> crate::Error {
    e.into()
}

/// Without parameter sets, the size and bit depth come from the container.
pub fn sps_from_config(_config: &HevcConfig) -> Result<Option<(u32, u32, u8, u16)>, crate::Error> {
    Ok(None)
}

pub fn sps_pixels(_nal_units: &[Vec<u8>]) -> Option<u64> {
    None
}

pub fn vui_colour(_file: &HeifFile<'_>, _id: ItemId) -> Result<Option<(u16, u16)>, crate::Error> {
    Ok(None)
}
