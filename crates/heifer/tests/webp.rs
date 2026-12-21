//! WebP files through the public functions: what each one gives with the `webp` feature, and the
//! error without it. The files are put together here from a few tiny bitstreams.

use std::io::Cursor;

use heifer::{
    DecodeControl, Error, MetadataPatch, Options, OutputColorSpace, PreviewOptions, Region,
    RenderingIntent,
};

/// A 16×12 picture made by `cwebp -q 40`.
const LOSSY: &[u8] =
    b"\xd0\x01\x00\x9d\x01\x2a\x10\x00\x0c\x00\x03\x80\x5a\x25\xb0\x02\x74\x01\x0e\xbc\
    \x26\xaf\x60\x00\xfe\xf1\x84\x17\x9e\x9c\x3f\xa1\xe4\xe3\x54\xff\xf8\x91\x47\x8f\x09\xba\x6e\
    \xe8\x6d\x34\xd0\xa7\x69\xbf\x7e\x6c\x1f\xf1\x3c\xeb\xd9\xa0\x00\x00";

/// The same picture by `cwebp -lossless`: see [`pixel`].
const LOSSLESS: &[u8] =
    b"\x2f\x0f\xc0\x02\x00\xb9\x32\x44\xf4\x3f\x76\x11\xd1\xff\x80\x99\xb6\x6d\x0c\xa2\
    \xfc\xd1\x76\xdb\xb7\x7b\x20\x04\x02\x49\xa8\xe3\x8e\x15\x13\xc0\xea\xa6\x1e\x70\xfd\x0f";

/// The bit of the VP8L header that announces transparency, in byte 4.
#[cfg(feature = "webp")]
const VP8L_ALPHA: u8 = 0x10;

fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(2), 0);
    out
}

fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
    let body = [b"WEBP".to_vec(), chunks.concat()].concat();
    chunk(b"RIFF", &body)
}

fn vp8x(flags: u8) -> Vec<u8> {
    chunk(b"VP8X", &[flags, 0, 0, 0, 15, 0, 0, 11, 0, 0])
}

/// Two frames that cover the canvas, of 40 and 60 ms, played `loops` times.
fn animation(loops: u8) -> Vec<u8> {
    let frame = |duration: u8, image: Vec<u8>| {
        // Offset 0, 16×12, no blending.
        let header = [0, 0, 0, 0, 0, 0, 15, 0, 0, 11, 0, 0, duration, 0, 0, 2];
        chunk(b"ANMF", &[header.to_vec(), image].concat())
    };
    riff(&[
        vp8x(0x02),
        chunk(b"ANIM", &[0, 0, 0, 0, loops, 0]),
        frame(40, chunk(b"VP8L", LOSSLESS)),
        frame(60, chunk(b"VP8 ", LOSSY)),
    ])
}

/// Calls each function on `file` and gives its name and result.
macro_rules! call {
    ($file:expr, $($name:ident($($arg:expr),*)),* $(,)?) => {
        vec![$((stringify!($name), heifer::$name($file, $($arg),*).map(|_| ()).map_err(|e| e.to_string()))),*]
    };
}

/// Every public function that takes a whole file, by whether it reads WebP.
#[test]
fn every_function_reads_webp_or_refuses_it_clearly() {
    let bytes = animation(0);
    let file = &bytes[..];
    let options = &Options::default();
    let preview = &PreviewOptions::default();
    let control = &DecodeControl::default();
    let region = Region::new(0, 0, 8, 8);
    let p3 = OutputColorSpace::DisplayP3;
    let (icc, intent) = (&profile(2.2)[..], RenderingIntent::Perceptual);
    let id = 1;
    let patch = &MetadataPatch::default();

    let mut reads = call!(
        file,
        read_info(),
        decode(),
        decode_with_options(options),
        decode_with_control(options, control),
        decode_rgba8(options),
        decode_rgba8_with_control(options, control),
        decode_srgb(),
        decode_srgb_with_options(options),
        decode_srgb_with_control(options, control),
        decode_srgb_rgba8(options),
        decode_srgb_rgba8_with_control(options, control),
        decode_display_p3(),
        decode_display_p3_with_options(options),
        decode_display_p3_rgba8(options),
        decode_color_space(p3),
        decode_color_space_with_options(p3, options),
        decode_color_space_rgba8(p3, options),
        decode_to_icc(icc, intent, false, options),
        decode_to_icc_rgba8(icc, intent, false, options),
        decode_all(),
        decode_all_with_options(options),
        decode_all_srgb_rgba8(options),
        decode_preview_rgba8(preview),
        decode_preview_rgba8_with_control(preview, control),
        read_metadata(),
        read_iptc(),
        read_sequence(),
        decode_sequence(),
        decode_sequence_with_options(options),
        decode_sequence_with_control(options, control),
        decode_sequence_frame(1),
        decode_sequence_frame_with_options(1, options),
        decode_sequence_frame_with_control(1, options, control),
    );
    reads.extend(call!(
        Cursor::new(file),
        read_info_reader(),
        decode_reader(),
        decode_reader_with_options(options),
        decode_reader_with_control(options, control),
        decode_reader_rgba8(options),
        decode_reader_rgba8_with_control(options, control),
        decode_reader_srgb_rgba8(options),
        decode_reader_srgb_with_control(options, control),
        decode_reader_srgb_rgba8_with_control(options, control),
        decode_reader_preview_rgba8(preview),
        decode_reader_preview_rgba8_with_control(preview, control),
        read_metadata_reader(),
        read_sequence_reader(),
        decode_sequence_reader(),
        decode_sequence_reader_with_options(options),
        decode_sequence_reader_with_control(options, control),
        decode_sequence_reader_frame(1),
        decode_sequence_reader_frame_with_options(1, options),
        decode_sequence_reader_frame_with_control(1, options, control),
    ));

    let mut refuses = call!(
        file,
        decode_region(region),
        decode_region_with_options(region, options),
        decode_region_with_control(region, options, control),
        decode_region_rgba8(region, options),
        decode_region_rgba8_with_control(region, options, control),
        decode_region_srgb(region),
        decode_region_srgb_with_options(region, options),
        decode_region_srgb_rgba8(region, options),
        decode_region_srgb_rgba8_with_control(region, options, control),
        auxiliary_images(),
        decode_auxiliary(id),
        decode_auxiliary_with_options(id, options),
        decode_auxiliary_urn(heifer::DEPTH_URN),
        decode_auxiliary_urn_with_options(heifer::DEPTH_URN, options),
        decode_thumbnail(),
        decode_thumbnail_with_options(options),
        decode_thumbnail_srgb_rgba8(options),
        read_regions(),
        remux_metadata(patch),
        remux_item_metadata(id, patch),
        read_gain_map(),
        read_gain_map_with_options(options),
        decode_hdr(),
        decode_hdr_with_options(options, 8.0),
        decode_hdr_with_control(options, 8.0, control),
        decode_hdr_region(region),
        decode_hdr_region_with_options(region, options, 8.0),
        decode_hdr_region_with_control(region, options, 8.0, control),
    );
    refuses.extend(call!(
        Cursor::new(file),
        decode_reader_region(region),
        decode_reader_region_with_options(region, options),
        decode_reader_region_with_control(region, options, control),
        decode_reader_region_rgba8(region, options),
        decode_reader_region_rgba8_with_control(region, options, control),
        decode_reader_region_srgb(region),
        decode_reader_region_srgb_with_options(region, options),
        decode_reader_region_srgb_rgba8(region, options),
        decode_reader_region_srgb_rgba8_with_control(region, options, control),
        decode_thumbnail_reader(),
        decode_thumbnail_reader_with_options(options),
        decode_thumbnail_reader_srgb_rgba8(options),
        read_gain_map_reader(options),
        decode_hdr_reader(),
        decode_hdr_reader_with_options(options, 8.0),
        decode_hdr_reader_with_control(options, 8.0, control),
        decode_hdr_reader_region(region),
        decode_hdr_reader_region_with_options(region, options, 8.0),
        decode_hdr_reader_region_with_control(region, options, 8.0, control),
        remux_metadata_reader(std::io::sink(), patch),
    ));
    let depth = heifer::DepthInfo::read(file, id);
    refuses.push((
        "DepthInfo::read",
        depth.map(|_| ()).map_err(|e| e.to_string()),
    ));

    for (name, result) in refuses {
        let error = result.expect_err(name);
        assert!(error.contains("WebP"), "{name}: {error}");
    }
    for (name, result) in reads {
        if cfg!(feature = "webp") {
            assert_eq!(result, Ok(()), "{name}");
        } else {
            let error = result.expect_err(name);
            assert!(
                error.contains("requires the `webp` feature"),
                "{name}: {error}"
            );
        }
    }
    assert!(matches!(
        heifer::decode_region(file, region),
        Err(Error::Unsupported(_))
    ));
}

/// An ICC profile with the primaries of Display P3 and a gamma curve.
fn profile(gamma: f32) -> Vec<u8> {
    let xyz = |v: [i32; 3]| {
        let mut out = b"XYZ \0\0\0\0".to_vec();
        v.iter()
            .for_each(|c| out.extend_from_slice(&c.to_be_bytes()));
        out
    };
    let mut curve = b"curv\0\0\0\0\0\0\0\x01".to_vec();
    curve.extend_from_slice(&((gamma * 256.0) as u16).to_be_bytes());
    curve.extend_from_slice(&[0, 0]);
    let tags = [
        (b"rXYZ", xyz([33756, 15805, -69])),
        (b"gXYZ", xyz([19133, 45366, 2745])),
        (b"bXYZ", xyz([10301, 4364, 51416])),
        (b"rTRC", curve.clone()),
        (b"gTRC", curve.clone()),
        (b"bTRC", curve),
    ];
    let mut out = vec![0; 128];
    out[8..10].copy_from_slice(&[2, 0x10]);
    out[12..24].copy_from_slice(b"mntrRGB XYZ ");
    out[36..40].copy_from_slice(b"acsp");
    out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
    let mut offset = 132 + 12 * tags.len();
    for (tag, data) in &tags {
        out.extend_from_slice(*tag);
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += data.len();
    }
    tags.iter()
        .for_each(|(_, data)| out.extend_from_slice(data));
    let size = (out.len() as u32).to_be_bytes();
    out[..4].copy_from_slice(&size);
    out
}

#[cfg(feature = "webp")]
mod with_the_feature {
    use super::*;
    use heifer::{DecodeProgress, FileKind, FileTypeResult, FourCC};
    use std::path::Path;
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    /// The pixels of [`LOSSLESS`].
    fn pixel(x: usize, y: usize) -> [u8; 4] {
        [
            x as u8 * 16,
            y as u8 * 20,
            if x < 8 { 200 } else { 40 },
            255,
        ]
    }

    fn picture() -> Vec<u8> {
        let pixels = (0..12).flat_map(|y| (0..16).flat_map(move |x| pixel(x, y)));
        pixels.collect()
    }

    fn lossy() -> Vec<u8> {
        riff(&[chunk(b"VP8 ", LOSSY)])
    }

    fn lossless() -> Vec<u8> {
        riff(&[chunk(b"VP8L", LOSSLESS)])
    }

    /// A lossy image with an uncompressed alpha plane.
    fn with_alpha() -> Vec<u8> {
        let plane: Vec<u8> = (0..192).collect();
        let alpha = chunk(b"ALPH", &[vec![0], plane].concat());
        riff(&[vp8x(0x10), alpha, chunk(b"VP8 ", LOSSY)])
    }

    fn rgba8(bytes: &[u8]) -> heifer::Image<u8> {
        heifer::decode_rgba8(bytes, &Options::default()).unwrap()
    }

    #[test]
    fn info_says_what_decoding_gives() {
        let mut announced = LOSSLESS.to_vec();
        announced[4] |= VP8L_ALPHA;
        let cases = [
            (lossy(), b"VP8 ", false, false),
            (lossless(), b"VP8L", false, false),
            (riff(&[chunk(b"VP8L", &announced)]), b"VP8L", true, false),
            (with_alpha(), b"VP8 ", true, false),
            (animation(0), b"VP8L", false, true),
        ];
        for (bytes, coding, alpha, animated) in cases {
            let info = heifer::read_info(&bytes).unwrap();
            assert_eq!((info.width, info.height, info.bit_depth), (16, 12, 8));
            assert_eq!(
                (info.kind, info.major_brand),
                (FileKind::WebP, FourCC(*b"WEBP"))
            );
            assert_eq!(info.item_type, FourCC(*coding));
            assert_eq!((info.has_alpha, info.has_sequence), (alpha, animated));
            assert!(info.has_primary_image);
            assert_eq!(heifer::read_info_reader(Cursor::new(&bytes)).unwrap(), info);

            let image = heifer::decode(&bytes).unwrap();
            assert_eq!((image.width, image.height, image.bit_depth), (16, 12, 8));
            assert_eq!(image.has_alpha, alpha);
            let narrow = rgba8(&bytes);
            assert_eq!(image.to_rgba8(), narrow.data);
            // What follows the RIFF chunk is not part of the file.
            let longer = Cursor::new([&bytes[..], b"more"].concat());
            assert_eq!(heifer::decode_reader(longer).unwrap(), image);
        }
        assert_eq!(FileKind::WebP.as_str(), "webp");
        assert_eq!(FileKind::WebP.mime_type(), "image/webp");
        assert_eq!(heifer::check_file_type(&lossy()), FileTypeResult::Supported);
        assert_eq!(
            heifer::check_file_type(b"RIFF\0\0\0\0"),
            FileTypeResult::MayBe
        );
        assert_eq!(
            heifer::check_file_type(b"RIFF\0\0\0\0WAVE"),
            FileTypeResult::No
        );
    }

    #[test]
    fn pixels() {
        assert_eq!(rgba8(&lossless()).data, picture());
        let alpha = rgba8(&with_alpha()).data;
        assert!(alpha.chunks(4).map(|p| p[3]).eq(0..192));
        // The colours are those of the same image without its alpha plane.
        let opaque = rgba8(&lossy()).data;
        assert!(
            alpha
                .chunks(4)
                .zip(opaque.chunks(4))
                .all(|(a, b)| a[..3] == b[..3])
        );
    }

    /// Lossless data may hold an alpha that their header says to ignore: the pixels of an
    /// [`heifer::Image`] without alpha are opaque.
    #[test]
    fn unannounced_alpha_is_ignored() {
        // 1×1, one code of a single symbol for each channel: red, green and blue 0, alpha 7.
        let mut bits = Vec::new();
        let mut put = |value: u32, count: u32| (0..count).for_each(|i| bits.push(value >> i & 1));
        put(0x2F, 8);
        put(0, 14 + 14);
        put(0, 1); // No alpha.
        put(0, 3 + 1 + 1 + 1); // Version, transform, colour cache, meta codes.
        for symbol in [0, 0, 0, 7, 0] {
            put(1, 1); // Simple code, of one symbol, on 8 bits.
            put(0, 1);
            put(1, 1);
            put(symbol, 8);
        }
        let mut data = vec![0; bits.len().div_ceil(8)];
        for (i, bit) in bits.iter().enumerate() {
            data[i / 8] |= (*bit as u8) << (i % 8);
        }
        assert_eq!(rgba8(&riff(&[chunk(b"VP8L", &data)])).data, [0, 0, 0, 255]);
        data[4] |= VP8L_ALPHA;
        assert_eq!(rgba8(&riff(&[chunk(b"VP8L", &data)])).data, [0, 0, 0, 7]);
    }

    /// Little-endian TIFF data whose only tag is an orientation of 6.
    const EXIF: &[u8] = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";

    #[test]
    fn metadata() {
        let icc = profile(1.8);
        for prefix in [&b""[..], b"Exif\0\0"] {
            let bytes = riff(&[
                vp8x(0x2C),
                chunk(b"ICCP", &icc),
                chunk(b"VP8L", LOSSLESS),
                chunk(b"EXIF", &[prefix, EXIF].concat()),
                chunk(b"XMP ", b"<x/>"),
            ]);
            let metadata = heifer::read_metadata(&bytes).unwrap();
            assert_eq!(metadata.exif.as_deref(), Some(EXIF));
            assert_eq!(metadata.xmp.as_deref(), Some(&b"<x/>"[..]));
            assert_eq!(metadata.icc_profile.as_ref(), Some(&icc));
            assert_eq!(metadata.exif_fields().unwrap().orientation(), Some(6));
            let reader = heifer::read_metadata_reader(Cursor::new(&bytes)).unwrap();
            assert_eq!(reader, metadata);
            // The pixels are not rotated.
            assert_eq!(rgba8(&bytes).data, picture());
        }
        assert_eq!(
            heifer::read_metadata(&lossless()).unwrap(),
            Default::default()
        );
    }

    /// The colours are converted as those of a HEIC file with the same pixels and profile.
    #[cfg(feature = "encoder")]
    #[test]
    fn colours_are_converted_like_those_of_heif() {
        let icc = profile(1.8);
        let options = heifer::EncodeOptions::new().with_format(heifer::EncodeFormat::Lossless);
        let pixels = heifer::decode(&lossless()).unwrap();
        let metadata = heifer::Metadata::default().with_icc_profile(icc.clone());
        let tagged = (
            riff(&[vp8x(0x20), chunk(b"ICCP", &icc), chunk(b"VP8L", LOSSLESS)]),
            heifer::encode_with_metadata(&pixels, &metadata, &options).unwrap(),
        );
        // HEIF files say that they are sRGB, WebP ones need not.
        let untagged = (lossless(), heifer::encode(&pixels, &options).unwrap());
        let (output, defaults) = (profile(2.2), Options::default());
        for (webp, heic) in [&tagged, &untagged] {
            for (function, name) in [
                (heifer::decode_srgb as fn(&[u8]) -> _, "srgb"),
                (heifer::decode_display_p3, "p3"),
            ] {
                assert_eq!(function(webp).unwrap(), function(heic).unwrap(), "{name}");
            }
            let to_icc = |bytes: &[u8]| {
                let intent = RenderingIntent::Perceptual;
                heifer::decode_to_icc(bytes, &output, intent, true, &defaults).unwrap()
            };
            assert_eq!(to_icc(webp), to_icc(heic));
        }
        assert_ne!(heifer::decode_srgb(&tagged.0).unwrap(), pixels);
        assert_eq!(heifer::decode_srgb(&untagged.0).unwrap(), pixels);
        let reader = Cursor::new(&tagged.0);
        assert_eq!(
            heifer::decode_reader_srgb_rgba8(reader, &defaults).unwrap(),
            heifer::decode_srgb_rgba8(&tagged.1, &defaults).unwrap()
        );
        let preview = PreviewOptions::new(8, 8);
        assert_eq!(
            heifer::decode_preview_rgba8(&tagged.0, &preview).unwrap(),
            heifer::decode_preview_rgba8(&tagged.1, &preview).unwrap()
        );
    }

    #[test]
    fn animations_are_sequences() {
        for loops in [0, 3] {
            let bytes = animation(loops);
            let info = heifer::read_sequence(&bytes).unwrap().unwrap();
            assert_eq!((info.width, info.height, info.start_delay), (16, 12, 0.0));
            let durations: Vec<f64> = info.frames.iter().map(|f| f.duration).collect();
            assert_eq!(durations, [0.04, 0.06]);
            assert!(info.frames.iter().all(|f| f.keyframe));
            assert_eq!(info.repeats_forever, loops == 0);
            let reader = heifer::read_sequence_reader(Cursor::new(&bytes)).unwrap();
            assert_eq!(reader, Some(info));
        }
        let bytes = animation(3);
        let expected = [lossless(), lossy()].map(|b| heifer::decode(&b).unwrap());
        let frames = heifer::decode_sequence(&bytes).unwrap();
        assert_eq!((frames.len(), frames.is_empty()), (2, false));
        assert_eq!(frames.size_hint().1, Some(2));
        assert_eq!(frames.map(Result::unwrap).collect::<Vec<_>>(), expected);
        let frames = heifer::decode_sequence_reader(Cursor::new(&bytes)).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames.map(Result::unwrap).collect::<Vec<_>>(), expected);
        for (index, expected) in expected.iter().enumerate() {
            assert_eq!(
                &heifer::decode_sequence_frame(&bytes, index).unwrap(),
                expected
            );
        }
        assert_eq!(heifer::decode(&bytes).unwrap(), expected[0]);
        for error in [
            heifer::decode_sequence_frame(&bytes, 2).unwrap_err(),
            heifer::decode_sequence_frame(&bytes, usize::MAX).unwrap_err(),
        ] {
            assert!(
                matches!(error, Error::Invalid("frame index out of range")),
                "{error}"
            );
        }
    }

    /// As for a HEIF file without an image sequence.
    #[test]
    fn a_still_image_is_not_a_sequence() {
        let bytes = lossless();
        assert_eq!(heifer::read_sequence(&bytes).unwrap(), None);
        for error in [
            heifer::decode_sequence(&bytes).unwrap_err(),
            heifer::decode_sequence_frame(&bytes, 0).unwrap_err(),
        ] {
            assert!(
                matches!(error, Error::Invalid("file has no image sequence")),
                "{error}"
            );
        }
        let error = heifer::decode_sequence_reader(Cursor::new(&bytes)).unwrap_err();
        assert!(
            matches!(error, heifer::ReadError::Heif(Error::Unsupported(_))),
            "{error}"
        );
    }

    #[test]
    fn limits() {
        let exact = Options::new().with_max_pixels(192);
        let small = Options::new().with_max_pixels(191);
        let no_memory = Options::new().with_max_memory_bytes(1);
        for bytes in [lossy(), lossless(), with_alpha(), animation(0)] {
            assert!(heifer::decode_with_options(&bytes, &exact).is_ok());
            let error = heifer::decode_with_options(&bytes, &small).unwrap_err();
            assert!(
                matches!(error, Error::Invalid("image size is zero or too large")),
                "{error}"
            );
            let error = heifer::decode_rgba8(&bytes, &no_memory).unwrap_err();
            assert!(
                matches!(error, Error::Invalid("image exceeds size limit")),
                "{error}"
            );
        }
        assert!(heifer::decode_sequence_with_options(&animation(0), &exact).is_ok());
        assert!(heifer::decode_sequence_with_options(&animation(0), &small).is_err());
        assert!(heifer::decode_sequence_with_options(&animation(0), &no_memory).is_err());
    }

    #[test]
    fn cancellation_and_progress() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let control = DecodeControl::new()
            .with_progress(move |progress: DecodeProgress| log.lock().unwrap().push(progress));
        let options = Options::default();
        let bytes = animation(0);
        let mut frames = heifer::decode_sequence_with_control(&bytes, &options, &control).unwrap();
        assert!(frames.next().unwrap().is_ok());
        control.cancel();
        assert!(matches!(frames.next(), Some(Err(Error::Cancelled))));
        assert!(frames.next().is_none());
        assert_eq!(*seen.lock().unwrap(), [DecodeProgress::new(1, 2)]);
        for error in [
            heifer::decode_with_control(&bytes, &options, &control).unwrap_err(),
            heifer::decode_sequence_with_control(&bytes, &options, &control).unwrap_err(),
            heifer::decode_sequence_frame_with_control(&bytes, 0, &options, &control).unwrap_err(),
        ] {
            assert!(matches!(error, Error::Cancelled), "{error}");
        }

        // The frames after the one asked for do not count.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let control = DecodeControl::new()
            .with_progress(move |progress: DecodeProgress| log.lock().unwrap().push(progress));
        heifer::decode_sequence_frame_with_control(&bytes, 0, &options, &control).unwrap();
        assert_eq!(*seen.lock().unwrap(), [DecodeProgress::new(1, 1)]);
    }

    /// Cut or changed files give errors or pixels, never a panic, and the same from a reader.
    #[test]
    fn damaged_files() {
        for bytes in [lossy(), lossless(), with_alpha(), animation(0)] {
            // An animation keeps the frames before the cut.
            let animated = heifer::read_info(&bytes).unwrap().has_sequence;
            for len in 0..bytes.len() - 1 {
                let cut = &bytes[..len];
                let image = heifer::decode(cut);
                assert!(animated || image.is_err(), "{len} of {}", bytes.len());
                let reader = heifer::decode_reader(Cursor::new(cut));
                assert_eq!(reader.ok(), image.ok());
                let _ = heifer::decode_sequence(cut).map(|frames| frames.count());
            }
            for at in 0..bytes.len() {
                let mut changed = bytes.clone();
                changed[at] ^= 0x55;
                let options = Options::new().with_max_pixels(1 << 16).with_max_threads(1);
                let _ = heifer::read_info(&changed);
                let _ = heifer::read_metadata(&changed);
                let _ = heifer::decode_with_options(&changed, &options);
                let _ = heifer::decode_sequence_with_options(&changed, &options)
                    .map(|frames| frames.count());
            }
        }
        let error = heifer::decode(&lossy()[..40]).unwrap_err();
        assert!(matches!(error, Error::WebP(_)), "{error}");
        assert!(error.to_string().starts_with("WebP: "), "{error}");
    }

    /// The `image` hooks do not take WebP over.
    #[cfg(feature = "image")]
    #[test]
    fn image_hooks_leave_webp_alone() {
        heifer::image_crate::register_image_decoder_hooks();
        assert!(!image::hooks::decoding_hook_registered("webp".as_ref()));
        assert_eq!(
            image::guess_format(&lossy()).ok(),
            Some(image::ImageFormat::WebP)
        );
        let options = Options::default();
        let decoder = heifer::image_crate::HeifDecoder::from_bytes(&lossy(), &options);
        assert!(decoder.is_err());
    }

    /// Larger files from the libwebp tools, against `dwebp` and the pixels they were made from.
    #[test]
    fn same_pixels_as_libwebp() {
        let run = |tool: &str, args: &[&str]| {
            let output = Command::new(tool).args(args).output().ok()?;
            assert!(output.status.success(), "{tool} {args:?}");
            Some(())
        };
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let path = |name: &str| dir.join(name).to_str().unwrap().to_owned();
        let (width, height) = (301, 203);
        let source = |name: &str, seed: usize, alpha: bool| {
            let mut pam = format!(
                "P7\nWIDTH {width}\nHEIGHT {height}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n"
            )
            .into_bytes();
            let start = pam.len();
            for i in 0..width * height {
                let (x, y) = (i % width, i / width);
                let noise = (i * 7919 + seed * 31) % 23;
                let a = if alpha {
                    (x * y / 40 + seed) as u8
                } else {
                    255
                };
                pam.extend([
                    (x + noise + seed * 40) as u8,
                    (y + noise) as u8,
                    (x ^ y) as u8,
                    a,
                ]);
            }
            std::fs::write(path(name), &pam).unwrap();
            pam.split_off(start)
        };
        source("webp-opaque.pam", 0, false);
        source("webp-alpha.pam", 1, true);
        let (webp, pam) = (path("webp-still.webp"), path("webp-still.pam"));
        for input in ["webp-opaque.pam", "webp-alpha.pam"] {
            for args in [&["-q", "75"][..], &["-lossless", "-exact"]] {
                let input = path(input);
                let args = [&["-quiet", &input, "-o", &webp], args].concat();
                if run("cwebp", &args).is_none()
                    || run("dwebp", &["-pam", &webp, "-o", &pam]).is_none()
                {
                    eprintln!("skipped: cwebp and dwebp are not installed");
                    return;
                }
                let (webp, pam) = (std::fs::read(&webp).unwrap(), std::fs::read(&pam).unwrap());
                let image = rgba8(&webp);
                assert_eq!(image.data.len(), 4 * width * height);
                assert!(pam.ends_with(&image.data), "{args:?}");
                let one = Options::new().with_max_threads(1);
                assert!(
                    heifer::decode_rgba8(&webp, &one).unwrap() == image,
                    "{args:?}"
                );
                assert!(
                    heifer::decode(&webp).unwrap().to_rgba8() == image.data,
                    "{args:?}"
                );
            }
        }

        let frames = [0, 1, 2].map(|i| source(&format!("webp-{i}.pam"), i, false));
        // img2webp reads PNG but not PAM: the frames go through lossless WebP.
        let mut args = ["-loop", "0", "-lossless", "-d", "70"]
            .map(String::from)
            .to_vec();
        for i in 0..3 {
            let frame = path(&format!("webp-{i}.webp"));
            let input = path(&format!("webp-{i}.pam"));
            run("cwebp", &["-quiet", "-lossless", &input, "-o", &frame]).unwrap();
            args.push(frame);
        }
        let animated = path("webp-animated.webp");
        args.extend(["-o".into(), animated.clone()]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if run("img2webp", &args).is_none() {
            eprintln!("skipped: img2webp is not installed");
            return;
        }
        let bytes = std::fs::read(&animated).unwrap();
        let info = heifer::read_sequence(&bytes).unwrap().unwrap();
        assert!(info.repeats_forever && info.frames.iter().all(|f| f.duration == 0.07));
        let decoded: Vec<_> = heifer::decode_sequence(&bytes)
            .unwrap()
            .map(|frame| frame.unwrap().to_rgba8())
            .collect();
        assert!(decoded == frames);
    }
}
