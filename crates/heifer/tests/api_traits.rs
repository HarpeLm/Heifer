//! Compile-time checks locking `Send + Sync` and standard trait bounds on `heifer`'s public API
//! for SemVer 1.0 stability.

use std::fmt::Debug;

#[cfg(feature = "_heif")]
use heifer::{
    ALPHA_URN, AuxiliaryImage, DEPTH_URN, Geometry, HeifFile, ItemId, MetadataAction,
    MetadataPatch, RegionItem, Regions, UserDescription, picture::ColorParams,
};
use heifer::{
    ContentLightLevel, Dataset, DecodeControl, DecodeProgress, DepthInfo, DepthRepresentation,
    Error, Exif, FileKind, FileTypeResult, FourCC, FrameInfo, GainMap, HdrImage, Image, ImageInfo,
    Iptc, MasteringDisplayColourVolume, Metadata, Options, PreviewOptions, ReadError, Region,
    Sample, SequenceFrames, SequenceInfo, SequenceReader, ToneMapCurve, Viewer,
};

fn assert_send<T: Send>() {}
fn assert_send_sync<T: Send + Sync>() {}
fn assert_unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
fn assert_debug<T: Debug>() {}
fn assert_clone<T: Clone>() {}
fn assert_copy<T: Copy>() {}
fn assert_partial_eq<T: PartialEq>() {}
fn assert_eq<T: PartialEq + Eq>() {}
fn assert_default<T: Default>() {}
fn assert_error<T: std::error::Error + Send + Sync + 'static>() {}

#[test]
fn public_errors_and_constants() {
    assert_error::<Error>();
    assert_debug::<Error>();
    assert_error::<ReadError>();
    assert_debug::<ReadError>();

    #[cfg(feature = "_heif")]
    {
        assert!(!ALPHA_URN.is_empty());
        assert!(!DEPTH_URN.is_empty());
    }
}

#[test]
fn public_options_and_info_types() {
    assert_send_sync::<Options>();
    assert_debug::<Options>();
    assert_copy::<Options>();
    assert_clone::<Options>();
    assert_default::<Options>();
    assert_eq::<Options>();

    assert_send_sync::<PreviewOptions>();
    assert_debug::<PreviewOptions>();
    assert_copy::<PreviewOptions>();
    assert_clone::<PreviewOptions>();
    assert_default::<PreviewOptions>();
    assert_eq::<PreviewOptions>();

    assert_send_sync::<Viewer>();
    assert_debug::<Viewer>();

    assert_send_sync::<FileTypeResult>();
    assert_debug::<FileTypeResult>();
    assert_copy::<FileTypeResult>();
    assert_clone::<FileTypeResult>();
    assert_eq::<FileTypeResult>();

    assert_send_sync::<FileKind>();
    assert_debug::<FileKind>();
    assert_copy::<FileKind>();
    assert_clone::<FileKind>();
    assert_eq::<FileKind>();

    assert_send_sync::<ImageInfo>();
    assert_debug::<ImageInfo>();
    assert_copy::<ImageInfo>();
    assert_clone::<ImageInfo>();
    assert_eq::<ImageInfo>();

    #[cfg(feature = "_heif")]
    {
        assert_send_sync::<ColorParams>();
        assert_debug::<ColorParams>();
        assert_copy::<ColorParams>();
        assert_clone::<ColorParams>();
        assert_eq::<ColorParams>();
    }
}

#[test]
fn public_image_metadata_and_container_types() {
    assert_send_sync::<Image<u8>>();
    assert_debug::<Image<u8>>();
    assert_clone::<Image<u8>>();
    assert_eq::<Image<u8>>();

    assert_send_sync::<Image<u16>>();
    assert_debug::<Image<u16>>();
    assert_clone::<Image<u16>>();
    assert_eq::<Image<u16>>();

    #[cfg(feature = "_heif")]
    {
        assert_send_sync::<AuxiliaryImage>();
        assert_debug::<AuxiliaryImage>();
        assert_clone::<AuxiliaryImage>();
        assert_eq::<AuxiliaryImage>();
    }

    assert_send_sync::<Metadata>();
    assert_debug::<Metadata>();
    assert_clone::<Metadata>();
    assert_default::<Metadata>();
    assert_eq::<Metadata>();

    assert_send_sync::<ContentLightLevel>();
    assert_debug::<ContentLightLevel>();
    assert_copy::<ContentLightLevel>();
    assert_clone::<ContentLightLevel>();
    assert_default::<ContentLightLevel>();
    assert_eq::<ContentLightLevel>();

    assert_send_sync::<MasteringDisplayColourVolume>();
    assert_debug::<MasteringDisplayColourVolume>();
    assert_copy::<MasteringDisplayColourVolume>();
    assert_clone::<MasteringDisplayColourVolume>();
    assert_default::<MasteringDisplayColourVolume>();
    assert_eq::<MasteringDisplayColourVolume>();

    #[cfg(feature = "_heif")]
    {
        assert_send_sync::<Regions>();
        assert_debug::<Regions>();
        assert_clone::<Regions>();
        assert_eq::<Regions>();
    }

    assert_send_sync::<Exif<'static>>();
    assert_debug::<Exif<'static>>();
    assert_copy::<Exif<'static>>();
    assert_clone::<Exif<'static>>();

    assert_send_sync::<Dataset<'static>>();
    assert_debug::<Dataset<'static>>();
    assert_copy::<Dataset<'static>>();
    assert_clone::<Dataset<'static>>();
    assert_eq::<Dataset<'static>>();

    assert_send_sync::<Iptc<'static>>();
    assert_debug::<Iptc<'static>>();
    assert_clone::<Iptc<'static>>();
    assert_eq::<Iptc<'static>>();

    assert_send_sync::<DepthRepresentation>();
    assert_debug::<DepthRepresentation>();
    assert_copy::<DepthRepresentation>();
    assert_clone::<DepthRepresentation>();
    assert_eq::<DepthRepresentation>();

    assert_send_sync::<DepthInfo>();
    assert_debug::<DepthInfo>();
    assert_clone::<DepthInfo>();
    assert_partial_eq::<DepthInfo>();

    assert_send_sync::<GainMap>();
    assert_debug::<GainMap>();
    assert_clone::<GainMap>();
    assert_partial_eq::<GainMap>();

    assert_send_sync::<HdrImage>();
    assert_debug::<HdrImage>();
    assert_clone::<HdrImage>();
    assert_partial_eq::<HdrImage>();

    assert_send_sync::<FrameInfo>();
    assert_debug::<FrameInfo>();
    assert_copy::<FrameInfo>();
    assert_clone::<FrameInfo>();
    assert_partial_eq::<FrameInfo>();

    assert_send_sync::<SequenceInfo>();
    assert_debug::<SequenceInfo>();
    assert_clone::<SequenceInfo>();
    assert_partial_eq::<SequenceInfo>();

    // `SequenceFrames` holds internal `mpsc::Receiver` channels (`Send + !Sync`).
    assert_send::<SequenceFrames<'static>>();
    assert_send_sync::<SequenceReader<std::io::Cursor<Vec<u8>>>>();

    assert_send_sync::<FourCC>();
    assert_debug::<FourCC>();
    assert_copy::<FourCC>();
    assert_clone::<FourCC>();
    assert_eq::<FourCC>();

    #[cfg(feature = "_heif")]
    {
        assert_send_sync::<ItemId>();
        assert_debug::<ItemId>();
        assert_copy::<ItemId>();
        assert_clone::<ItemId>();
        assert_eq::<ItemId>();

        assert_send_sync::<Geometry>();
        assert_debug::<Geometry>();
        assert_clone::<Geometry>();
        assert_eq::<Geometry>();

        assert_send_sync::<RegionItem>();
        assert_debug::<RegionItem>();
        assert_clone::<RegionItem>();
        assert_eq::<RegionItem>();

        assert_send_sync::<UserDescription>();
        assert_debug::<UserDescription>();
        assert_clone::<UserDescription>();
        assert_eq::<UserDescription>();

        assert_send_sync::<HeifFile<'static>>();
        assert_debug::<HeifFile<'static>>();
    }
}

#[cfg(any(
    feature = "heic-encoder",
    feature = "avif-encoder",
    feature = "webp-encoder",
    feature = "tiff-encoder",
    feature = "png-encoder"
))]
#[test]
fn public_encoder_types() {
    use heifer::{EncodeFormat, EncodeOptions, EncodeSpeed};

    assert_send_sync::<EncodeFormat>();
    assert_debug::<EncodeFormat>();
    assert_copy::<EncodeFormat>();
    assert_clone::<EncodeFormat>();
    assert_default::<EncodeFormat>();
    assert_eq::<EncodeFormat>();

    assert_send_sync::<EncodeSpeed>();
    assert_debug::<EncodeSpeed>();
    assert_copy::<EncodeSpeed>();
    assert_clone::<EncodeSpeed>();
    assert_default::<EncodeSpeed>();
    assert_eq::<EncodeSpeed>();

    assert_send_sync::<EncodeOptions>();
    assert_debug::<EncodeOptions>();
    assert_copy::<EncodeOptions>();
    assert_clone::<EncodeOptions>();
    assert_default::<EncodeOptions>();
}

#[cfg(feature = "image")]
#[test]
fn public_image_crate_types() {
    use heifer::image_crate::{HeifDecoder, HeifSequenceDecoder};

    assert_send_sync::<HeifDecoder>();
    assert_send::<HeifSequenceDecoder>();
    assert_send_sync::<HeifSequenceDecoder>();

    #[cfg(any(
        feature = "heic-encoder",
        feature = "avif-encoder",
        feature = "webp-encoder",
        feature = "tiff-encoder",
        feature = "png-encoder"
    ))]
    {
        use heifer::image_crate::HeifEncoder;
        assert_send_sync::<HeifEncoder<Vec<u8>>>();
    }
}

#[test]
fn public_v1_2_types() {
    assert_send_sync::<Region>();
    assert_debug::<Region>();
    assert_copy::<Region>();
    assert_clone::<Region>();
    assert_default::<Region>();
    assert_eq::<Region>();

    assert_send_sync::<DecodeProgress>();
    assert_debug::<DecodeProgress>();
    assert_copy::<DecodeProgress>();
    assert_clone::<DecodeProgress>();
    assert_eq::<DecodeProgress>();

    assert_send_sync::<DecodeControl>();
    assert_unwind_safe::<DecodeControl>();
    assert_unwind_safe::<SequenceFrames<'static>>();
    assert_debug::<DecodeControl>();
    assert_clone::<DecodeControl>();
    assert_default::<DecodeControl>();

    assert_send_sync::<ToneMapCurve>();
    assert_debug::<ToneMapCurve>();
    assert_copy::<ToneMapCurve>();
    assert_clone::<ToneMapCurve>();
    assert_default::<ToneMapCurve>();
    assert_eq::<ToneMapCurve>();

    #[cfg(feature = "_heif")]
    {
        assert_send_sync::<MetadataAction<'static>>();
        assert_debug::<MetadataAction<'static>>();
        assert_copy::<MetadataAction<'static>>();
        assert_clone::<MetadataAction<'static>>();
        assert_default::<MetadataAction<'static>>();
        assert_eq::<MetadataAction<'static>>();

        assert_send_sync::<MetadataPatch<'static>>();
        assert_debug::<MetadataPatch<'static>>();
        assert_copy::<MetadataPatch<'static>>();
        assert_clone::<MetadataPatch<'static>>();
        assert_default::<MetadataPatch<'static>>();
        assert_eq::<MetadataPatch<'static>>();
    }
}

/// `Image`, `Sample`, `DecodeControl` and `DecodeProgress` come from `heifer-core`, where
/// cargo-semver-checks does not see that `heifer` still exports them: the exact signatures that
/// callers rely on.
#[test]
fn types_of_heifer_core() {
    fn samples<S: Sample>() {
        let _: fn(u8) -> u8 = S::depth;
        let _: fn(u16) -> S = S::from_u16;
        let _: fn(S) -> u16 = S::to_u16;
        let _: fn(u32, u32, u8, bool, Vec<S>) -> Image<S> = Image::new;
        let _: fn(u32, u32, u8, [S; 4]) -> Image<S> = Image::filled_samples;
        let _: fn(&Image<S>) -> u16 = Image::max_value;
        let _: fn(&Image<S>, u32, u32, u32, u32) -> Image<S> = Image::crop;
        let _: fn(&Image<S>, u8) -> Image<S> = Image::rotate_ccw;
        let _: fn(&Image<S>, bool) -> Image<S> = Image::mirror;
        let _: fn(&mut Image<S>, &Image<S>, i64, i64) = Image::draw;
    }
    samples::<u8>();
    samples::<u16>();

    // Without a parameter, an image has `u16` samples.
    const IMAGE: Image = Image::new(1, 1, 8, true, Vec::new());
    let Image {
        width,
        height,
        bit_depth,
        has_alpha,
        data,
        ..
    } = IMAGE;
    let _: (u32, u32, u8, bool, Vec<u16>) = (width, height, bit_depth, has_alpha, data);
    let _: fn(u32, u32, u8, [u16; 4]) -> Image = Image::filled;
    let _: [fn(&Image) -> Vec<u8>; 4] = [
        Image::to_rgba8,
        Image::to_rgb8,
        Image::to_bgra8,
        Image::to_bgr8,
    ];
    let _: [fn(Image<u8>) -> Vec<u8>; 3] = [Image::into_rgb8, Image::into_bgra8, Image::into_bgr8];

    const PROGRESS: DecodeProgress = DecodeProgress::new(1, 2);
    let _: (usize, usize) = (PROGRESS.completed, PROGRESS.total);
    let control: DecodeControl = DecodeControl::new().with_progress(|_: DecodeProgress| {});
    control.report_progress(PROGRESS);
    control.cancel();
    let cancelled: bool = control.is_cancelled();
    assert!(cancelled);
}
