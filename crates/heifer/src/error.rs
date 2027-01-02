//! Public error type for `heifer`.

/// Errors produced while decoding or encoding a file.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The HEIF container is invalid.
    #[cfg(feature = "_heif")]
    Container(heifer_isobmff::Error),
    /// An HEVC bitstream could not be decoded.
    #[cfg(feature = "heic")]
    Hevc(heifer_hevc_dec::Error),
    /// An AV1 bitstream (AVIF) could not be decoded.
    #[cfg(feature = "avif")]
    Av1(heifer_av1_dec::Error),
    /// A WebP file could not be decoded.
    #[cfg(feature = "webp")]
    WebP(heifer_webp_dec::Error),
    /// A TIFF file could not be decoded, or encoded.
    #[cfg(any(feature = "tiff", feature = "tiff-encoder"))]
    Tiff(heifer_tiff::Error),
    /// A PNG file could not be decoded, or encoded.
    #[cfg(any(feature = "png", feature = "png-encoder"))]
    Png(heifer_png::Error),
    /// A JPEG thumbnail could not be decoded.
    #[cfg(feature = "jpeg")]
    Jpeg(heifer_jpeg::Error),
    /// An image could not be encoded.
    #[cfg(feature = "heic-encoder")]
    Encode(heifer_hevc_enc::Error),
    /// An image could not be encoded as AVIF.
    #[cfg(feature = "avif-encoder")]
    Av1Encode(heifer_av1_enc::Error),
    /// An image could not be encoded as WebP.
    #[cfg(feature = "webp-encoder")]
    WebPEncode(heifer_webp_enc::Error),
    /// The file uses a feature heifer does not support yet, or the crate feature is disabled.
    Unsupported(String),
    /// The file is inconsistent.
    Invalid(&'static str),
    /// Decoding was cancelled via [`crate::DecodeControl::cancel`].
    Cancelled,
    /// The image is larger than [`crate::Options::max_pixels`] or
    /// [`crate::Options::max_memory_bytes`] allow. The file itself can be valid.
    LimitExceeded(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(feature = "_heif")]
            Self::Container(err) => write!(f, "container: {err}"),
            #[cfg(feature = "heic")]
            Self::Hevc(err) => write!(f, "HEVC: {err}"),
            #[cfg(feature = "avif")]
            Self::Av1(err) => write!(f, "AV1: {err}"),
            #[cfg(feature = "webp")]
            Self::WebP(err) => write!(f, "WebP: {err}"),
            #[cfg(any(feature = "tiff", feature = "tiff-encoder"))]
            Self::Tiff(err) => write!(f, "TIFF: {err}"),
            #[cfg(any(feature = "png", feature = "png-encoder"))]
            Self::Png(err) => write!(f, "PNG: {err}"),
            #[cfg(feature = "jpeg")]
            Self::Jpeg(err) => write!(f, "JPEG: {err}"),
            #[cfg(feature = "heic-encoder")]
            Self::Encode(err) => write!(f, "HEVC encoding: {err}"),
            #[cfg(feature = "avif-encoder")]
            Self::Av1Encode(err) => write!(f, "AV1 encoding: {err}"),
            #[cfg(feature = "webp-encoder")]
            Self::WebPEncode(err) => write!(f, "WebP encoding: {err}"),
            Self::Unsupported(msg) => write!(f, "unsupported: {msg}"),
            Self::Invalid(msg) => write!(f, "invalid file: {msg}"),
            Self::Cancelled => f.write_str("decoding cancelled"),
            Self::LimitExceeded(msg) => write!(f, "over the decoding limits: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            #[cfg(feature = "_heif")]
            Self::Container(err) => Some(err),
            #[cfg(feature = "heic")]
            Self::Hevc(err) => Some(err),
            #[cfg(feature = "avif")]
            Self::Av1(_) => None,
            #[cfg(feature = "webp")]
            Self::WebP(err) => Some(err),
            #[cfg(any(feature = "tiff", feature = "tiff-encoder"))]
            Self::Tiff(err) => Some(err),
            #[cfg(any(feature = "png", feature = "png-encoder"))]
            Self::Png(err) => Some(err),
            #[cfg(feature = "jpeg")]
            Self::Jpeg(err) => Some(err),
            #[cfg(feature = "heic-encoder")]
            Self::Encode(err) => Some(err),
            #[cfg(feature = "avif-encoder")]
            Self::Av1Encode(err) => Some(err),
            #[cfg(feature = "webp-encoder")]
            Self::WebPEncode(err) => Some(err),
            Self::Unsupported(_) | Self::Invalid(_) | Self::Cancelled | Self::LimitExceeded(_) => {
                None
            }
        }
    }
}

#[cfg(feature = "_heif")]
impl From<heifer_isobmff::Error> for Error {
    fn from(err: heifer_isobmff::Error) -> Self {
        Self::Container(err)
    }
}

#[cfg(feature = "heic")]
impl From<heifer_hevc_dec::Error> for Error {
    fn from(err: heifer_hevc_dec::Error) -> Self {
        match err {
            heifer_hevc_dec::Error::Cancelled => Self::Cancelled,
            heifer_hevc_dec::Error::Unimplemented(
                msg @ "picture larger than the configured size limit",
            ) => Self::LimitExceeded(msg),
            err => Self::Hevc(err),
        }
    }
}

#[cfg(any(feature = "tiff", feature = "tiff-encoder"))]
impl From<heifer_tiff::Error> for Error {
    fn from(e: heifer_tiff::Error) -> Self {
        use heifer_tiff::Error as E;
        match e {
            E::Limits => Self::LimitExceeded("image exceeds size limit"),
            E::UnsupportedBigTiff
            | E::UnsupportedCompression(_)
            | E::UnsupportedPhotometric(_)
            | E::UnsupportedBitsPerSample(_)
            | E::UnsupportedSamplesPerPixel(_)
            | E::UnsupportedPlanarConfiguration(_)
            | E::UnsupportedFillOrder(_)
            | E::UnsupportedPredictor(_)
            | E::UnsupportedSampleFormat(_)
            | E::UnsupportedSubSampling(..) => Self::Unsupported(format!("TIFF: {e}")),
            e => Self::Tiff(e),
        }
    }
}

#[cfg(any(feature = "png", feature = "png-encoder"))]
impl From<heifer_png::Error> for Error {
    fn from(e: heifer_png::Error) -> Self {
        match e {
            heifer_png::Error::Limits => Self::LimitExceeded("image exceeds size limit"),
            e => Self::Png(e),
        }
    }
}

#[cfg(feature = "heic-encoder")]
impl From<heifer_hevc_enc::Error> for Error {
    fn from(err: heifer_hevc_enc::Error) -> Self {
        Self::Encode(err)
    }
}

#[cfg(feature = "avif-encoder")]
impl From<heifer_av1_enc::Error> for Error {
    fn from(err: heifer_av1_enc::Error) -> Self {
        Self::Av1Encode(err)
    }
}

#[cfg(feature = "webp-encoder")]
impl From<heifer_webp_enc::Error> for Error {
    fn from(err: heifer_webp_enc::Error) -> Self {
        match err {
            heifer_webp_enc::Error::Unsupported(what) => Self::Unsupported(what.into()),
            err => Self::WebPEncode(err),
        }
    }
}
