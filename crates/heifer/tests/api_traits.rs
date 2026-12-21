//! Compile-time checks locking `Send + Sync` and standard trait bounds on `heifer`'s public API
//! for SemVer 1.0 stability.

use std::fmt::Debug;

use heifer::{
    ALPHA_URN, AuxiliaryImage, ContentLightLevel, DEPTH_URN, Dataset, DecodeControl,
    DecodeProgress, DepthInfo, DepthRepresentation, Error, Exif, FileKind, FileTypeResult, FourCC,
    FrameInfo, GainMap, Geometry, HdrImage, HeifFile, Image, ImageInfo, Iptc, ItemId,
    MasteringDisplayColourVolume, Metadata, MetadataAction, MetadataPatch, Options, PreviewOptions,
    ReadError, Region, RegionItem, Regions, SequenceFrames, SequenceInfo, SequenceReader,
    ToneMapCurve, UserDescription, color::ColorParams,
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

    assert!(!ALPHA_URN.is_empty());
    assert!(!DEPTH_URN.is_empty());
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

    assert_send_sync::<ColorParams>();
    assert_debug::<ColorParams>();
    assert_copy::<ColorParams>();
    assert_clone::<ColorParams>();
    assert_eq::<ColorParams>();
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

    assert_send_sync::<AuxiliaryImage>();
    assert_debug::<AuxiliaryImage>();
    assert_clone::<AuxiliaryImage>();
    assert_eq::<AuxiliaryImage>();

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

    assert_send_sync::<Regions>();
    assert_debug::<Regions>();
    assert_clone::<Regions>();
    assert_eq::<Regions>();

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

#[cfg(feature = "encoder")]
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

    #[cfg(feature = "encoder")]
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
