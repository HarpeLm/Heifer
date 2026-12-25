/// An image with the channels of a JPEG file: gray, RGB or CMYK, with 8 bits per sample.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Samples {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Samples per pixel: 1 (gray), 3 (RGB) or 4 (CMYK, where 0 is no ink and 255 the most).
    pub channels: u8,
    /// The samples, row by row and pixel by pixel.
    pub data: Vec<u8>,
}

impl Samples {
    /// An image of these samples. The encoder checks their number.
    pub const fn new(width: u32, height: u32, channels: u8, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            channels,
            data,
        }
    }
}
