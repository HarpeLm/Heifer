/// The samples of an image, by type.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SampleData {
    /// 8-bit samples.
    U8(Vec<u8>),
    /// 16-bit samples.
    U16(Vec<u16>),
}

/// An image with the channels of a PNG file: gray, gray and alpha, RGB or RGBA.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Samples {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Samples per pixel: 1 (gray), 2 (gray, alpha), 3 (RGB) or 4 (RGBA). Alpha is straight.
    pub channels: u8,
    /// The samples, row by row and pixel by pixel.
    pub data: SampleData,
}

impl Samples {
    /// An image of these samples. The encoder checks their number.
    pub const fn new(width: u32, height: u32, channels: u8, data: SampleData) -> Self {
        Self {
            width,
            height,
            channels,
            data,
        }
    }
}
