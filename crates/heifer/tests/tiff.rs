//! TIFF files through the public functions: what each one gives with the `tiff` feature, and the
//! error without it.

mod support;

use heifer_tiff::{EncodeOptions, SampleData, Samples};
use support::profile;

/// A 16×12 page of `channels` samples per pixel.
fn page(channels: u16, sample: impl Fn(usize) -> u8) -> Samples {
    let data = (0..16 * 12 * usize::from(channels)).map(sample).collect();
    Samples::new(16, 12, channels, SampleData::U8(data))
}

fn rgb() -> Samples {
    page(3, |i| (i * 7 % 251) as u8)
}

fn file(samples: &Samples, options: &EncodeOptions) -> Vec<u8> {
    heifer_tiff::encode_samples(samples, options).unwrap()
}

#[test]
fn every_function_reads_tiff_or_refuses_it_clearly() {
    let (icc, mut big) = (profile(2.2), EncodeOptions::default());
    big.big_tiff = true;
    for options in [EncodeOptions::default(), big] {
        let file = file(&rgb(), &options);
        support::check(&file, &icc, "TIFF", cfg!(feature = "tiff"), false);
    }
    let known = heifer::check_file_type(&file(&rgb(), &EncodeOptions::default()));
    let expected = match cfg!(feature = "tiff") {
        true => heifer::FileTypeResult::Supported,
        false => heifer::FileTypeResult::No,
    };
    assert_eq!(known, expected);
}

#[cfg(feature = "tiff")]
mod with_the_feature {
    use super::*;
    use heifer::{Error, FileKind, FourCC, Options};
    use heifer_tiff::Compression;
    use std::io::{Cursor, Read, Seek, SeekFrom};

    /// The profile, as one for the pixels of another colour space.
    #[cfg(all(feature = "color", feature = "metadata"))]
    fn profile_for(space: &[u8; 4]) -> Vec<u8> {
        let mut icc = profile(1.8);
        icc[16..20].copy_from_slice(space);
        icc
    }

    fn with_profile(icc: Vec<u8>) -> EncodeOptions {
        let mut options = EncodeOptions::default();
        options.metadata.icc = Some(icc);
        options
    }

    #[test]
    fn info_says_what_decoding_gives() {
        let defaults = EncodeOptions::default();
        let mut big = defaults.clone();
        (big.byte_order, big.big_tiff) = (heifer_tiff::ByteOrder::Big, true);
        let mut fax = defaults.clone();
        fax.compression = Compression::Group4;
        let deep = Samples::new(2, 1, 1, SampleData::U16(vec![0x1234, 0xFFFF]));
        let float = Samples::new(2, 1, 1, SampleData::F32(vec![0.5, 7.0]));
        for (file, depth, alpha, first) in [
            (file(&rgb(), &defaults), 8, false, [0, 7, 14, 255]),
            (file(&rgb(), &big), 8, false, [0, 7, 14, 255]),
            (
                file(&page(4, |i| i as u8), &defaults),
                8,
                true,
                [0, 1, 2, 3],
            ),
            (file(&page(1, |_| 9), &defaults), 8, false, [9, 9, 9, 255]),
            // One bit per sample in the file.
            (file(&page(1, |_| 255), &fax), 8, false, [255; 4]),
            (
                file(&deep, &defaults),
                16,
                false,
                [0x1234, 0x1234, 0x1234, 0xFFFF],
            ),
            (
                file(&float, &defaults),
                16,
                false,
                [0x8000, 0x8000, 0x8000, 0xFFFF],
            ),
        ] {
            let info = heifer::read_info(&file).unwrap();
            assert_eq!((info.bit_depth, info.has_alpha), (depth, alpha));
            assert_eq!(
                (info.kind, info.item_type),
                (FileKind::Tiff, FourCC(*b"TIFF"))
            );
            assert!(info.has_primary_image && !info.has_sequence);
            assert_eq!(heifer::read_info_reader(Cursor::new(&file)).unwrap(), info);

            let image = heifer::decode(&file).unwrap();
            assert_eq!(
                (image.width, image.height, image.bit_depth, image.has_alpha),
                (info.width, info.height, info.bit_depth, info.has_alpha)
            );
            assert_eq!(image.data[..4], first);
            assert_eq!(heifer::decode_reader(Cursor::new(&file)).unwrap(), image);
            let narrow = heifer::decode_rgba8(&file, &Options::default()).unwrap();
            assert_eq!(narrow.data, image.to_rgba8());
        }
        assert_eq!(FileKind::Tiff.as_str(), "tiff");
        assert_eq!(FileKind::Tiff.mime_type(), "image/tiff");
    }

    #[cfg(feature = "metadata")]
    #[test]
    fn metadata() {
        let mut options = with_profile(profile(1.8));
        options.metadata.xmp = Some(b"<x/>".to_vec());
        options.metadata.orientation = Some(heifer_tiff::Orientation::RightTop);
        options.metadata.make = Some("Maker".into());
        let file = file(&rgb(), &options);
        let metadata = heifer::read_metadata(&file).unwrap();
        assert_eq!(metadata.icc_profile, options.metadata.icc);
        assert_eq!(metadata.xmp, options.metadata.xmp);
        let exif = metadata.exif_fields().unwrap();
        assert_eq!((exif.orientation(), exif.make()), (Some(6), Some("Maker")));
        let reader = heifer::read_metadata_reader(Cursor::new(&file)).unwrap();
        assert_eq!(reader, metadata);
        // The pixels are not rotated.
        assert_eq!(heifer::decode(&file).unwrap().width, 16);
    }

    #[cfg(all(feature = "color", feature = "metadata"))]
    #[test]
    fn profiles_of_other_pixels_are_left_out() {
        let gray = page(1, |i| i as u8);
        for (samples, space, kept) in [
            (rgb(), b"RGB ", true),
            (gray.clone(), b"RGB ", true),
            (gray, b"GRAY", true),
            (rgb(), b"GRAY", false),
            (rgb(), b"CMYK", false),
            (rgb(), b"Lab ", false),
        ] {
            let icc = profile_for(space);
            let file = file(&samples, &with_profile(icc.clone()));
            let read = heifer::read_metadata(&file).unwrap().icc_profile;
            assert_eq!(read, kept.then_some(icc));
            if !kept {
                let srgb = heifer::decode_srgb(&file).unwrap();
                assert_eq!(srgb, heifer::decode(&file).unwrap());
            }
        }
    }

    /// The colours are converted as those of a HEIC file with the same pixels and profile.
    #[cfg(all(
        feature = "heic",
        feature = "heic-encoder",
        feature = "color",
        feature = "metadata"
    ))]
    #[test]
    fn colours_are_converted_like_those_of_heif() {
        let lossless = heifer::EncodeOptions::new().with_format(heifer::EncodeFormat::Lossless);
        let (icc, output, defaults) = (profile(1.8), profile(2.2), Options::default());
        let tagged = file(&rgb(), &with_profile(icc.clone()));
        let untagged = file(&rgb(), &EncodeOptions::default());
        let pixels = heifer::decode(&tagged).unwrap();
        for (tiff, icc) in [(&tagged, Some(icc)), (&untagged, None)] {
            let mut metadata = heifer::Metadata::default();
            metadata.icc_profile = icc;
            let heic = heifer::encode_with_metadata(&pixels, &metadata, &lossless).unwrap();
            for function in [
                heifer::decode_srgb as fn(&[u8]) -> _,
                heifer::decode_display_p3,
            ] {
                assert_eq!(function(tiff).unwrap(), function(&heic).unwrap());
            }
            let to_icc = |bytes: &[u8]| {
                let intent = heifer::RenderingIntent::Perceptual;
                heifer::decode_to_icc(bytes, &output, intent, true, &defaults).unwrap()
            };
            assert_eq!(to_icc(tiff), to_icc(&heic));
            let preview = heifer::PreviewOptions::new(8, 8);
            assert_eq!(
                heifer::decode_preview_rgba8(tiff, &preview).unwrap(),
                heifer::decode_preview_rgba8(&heic, &preview).unwrap()
            );
        }
        assert_ne!(heifer::decode_srgb(&tagged).unwrap(), pixels);
        assert_eq!(heifer::decode_srgb(&untagged).unwrap(), pixels);
    }

    /// Two pages of the same pixels, the first one with a profile.
    fn pages() -> Vec<u8> {
        let mut file = Cursor::new(Vec::new());
        let mut encoder = heifer_tiff::Encoder::new(&mut file, &EncodeOptions::default());
        for options in [with_profile(profile(1.8)), EncodeOptions::default()] {
            encoder.start_page(12, &options.metadata).unwrap();
            encoder.write_rows(&rgb()).unwrap();
        }
        encoder.finish().unwrap();
        file.into_inner()
    }

    #[test]
    fn all_pages_with_their_own_profile() {
        let (file, options) = (pages(), Options::default());
        let first = heifer::decode(&file).unwrap();
        assert_eq!(heifer::decode_all(&file).unwrap(), [first.clone(), first]);
        #[cfg(feature = "color")]
        {
            let srgb = heifer::decode_all_srgb_rgba8(&file, &options).unwrap();
            assert_eq!(srgb[0], heifer::decode_srgb_rgba8(&file, &options).unwrap());
            assert_eq!(srgb[1], heifer::decode_rgba8(&file, &options).unwrap());
            assert_ne!(srgb[0], srgb[1]);
        }
        #[cfg(not(feature = "color"))]
        let _ = options;
    }

    #[test]
    fn limits() {
        let file = pages();
        let exact = Options::new().with_max_pixels(192);
        heifer::decode_with_options(&file, &exact).unwrap();
        heifer::decode_all_with_options(&file, &exact).unwrap();
        for options in [
            Options::new().with_max_pixels(191),
            Options::new().with_max_memory_bytes(1),
            Options::new().with_max_memory_bytes(1000),
        ] {
            let error = heifer::decode_with_options(&file, &options).unwrap_err();
            assert!(
                matches!(error, Error::LimitExceeded("image exceeds size limit")),
                "{error}"
            );
            assert!(heifer::decode_all_with_options(&file, &options).is_err());
        }
        // Nothing is decoded.
        assert_eq!(heifer::read_info(&file).unwrap().width, 16);
    }

    /// The functions about the first page agree on the files they read.
    fn check_first_page(file: &[u8]) {
        let image = heifer::decode(file);
        let tiff = heifer_tiff::decode(file);
        assert_eq!(image.is_ok(), tiff.is_ok());
        if let Ok(image) = image {
            let info = heifer::read_info(file).unwrap();
            assert_eq!((info.width, info.height), (image.width, image.height));
            #[cfg(feature = "metadata")]
            heifer::read_metadata(file).unwrap();
            #[cfg(feature = "color")]
            heifer::decode_srgb(file).unwrap();
        }
    }

    #[test]
    fn a_damaged_link_leaves_the_first_page_readable() {
        let file = pages();
        let u32_at = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap());
        let first = u32_at(4);
        let entries = u16::from_le_bytes([file[first as usize], file[first as usize + 1]]);
        let link = first as usize + 2 + 12 * usize::from(entries);
        assert_ne!(u32_at(link), 0);
        // A loop, a page outside of the file, and a link that is one of the last bytes.
        for next in [first, u32::MAX, file.len() as u32 - 1] {
            let mut damaged = file.clone();
            damaged[link..link + 4].copy_from_slice(&next.to_le_bytes());
            heifer::decode(&damaged).unwrap();
            check_first_page(&damaged);
            heifer::decode_all(&damaged).unwrap_err();
        }
        // The directory moved to the end, without its link: not a page any more.
        let mut cut = file.clone();
        cut[4..8].copy_from_slice(&(file.len() as u32).to_le_bytes());
        cut.extend_from_slice(&file[first as usize..link]);
        heifer::decode(&cut).unwrap_err();
        check_first_page(&cut);
    }

    #[test]
    fn damaged_files() {
        let file = pages();
        for end in 0..file.len() {
            check_first_page(&file[..end]);
            let _ = heifer::decode_all(&file[..end]);
            let reader = heifer::decode_reader(Cursor::new(&file[..end]));
            assert_eq!(reader.ok(), heifer::decode(&file[..end]).ok());
        }
        let error = heifer::decode(&file[..100]).unwrap_err();
        assert!(matches!(error, Error::Tiff(_)), "{error}");
    }

    /// A file that counts the bytes read from it.
    struct Counting<'a> {
        file: Cursor<&'a [u8]>,
        read: usize,
    }

    impl<'a> Counting<'a> {
        fn new(file: &'a [u8]) -> Self {
            let file = Cursor::new(file);
            Self { file, read: 0 }
        }
    }

    impl Read for Counting<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let length = self.file.read(buffer)?;
            self.read += length;
            Ok(length)
        }
    }

    impl Seek for Counting<'_> {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.file.seek(to)
        }
    }

    /// The information and the metadata are those of the file in memory, and leave the reader at
    /// the end. Gives the number of bytes read for each one.
    fn check_reader(file: &[u8]) -> [usize; 2] {
        let mut reader = Counting::new(file);
        let info = heifer::read_info_reader(&mut reader);
        assert_eq!(debug(info), debug(heifer::read_info(file)));
        assert_eq!(reader.file.position(), file.len() as u64);
        let info = reader.read;
        reader.read = 0;
        let metadata = heifer::read_metadata_reader(&mut reader);
        assert_eq!(debug(metadata), debug(heifer::read_metadata(file)));
        assert_eq!(reader.file.position(), file.len() as u64);
        [info, reader.read]
    }

    fn debug<T: std::fmt::Debug, E: std::fmt::Display>(result: Result<T, E>) -> String {
        match result {
            Ok(value) => format!("{value:?}"),
            Err(error) => format!("error: {error}"),
        }
    }

    /// Three pages of 1.2 MB, uncompressed, with metadata after the pixels of the first one.
    fn large(big_endian: bool, big_tiff: bool) -> Vec<u8> {
        let mut options = with_profile(profile(1.8));
        options.compression = Compression::None;
        options.big_tiff = big_tiff;
        if big_endian {
            options.byte_order = heifer_tiff::ByteOrder::Big;
        }
        options.metadata.xmp = Some(vec![b' '; 30_000]);
        options.metadata.make = Some("A maker with a long name".into());
        let page = Samples::new(800, 500, 3, SampleData::U8(vec![7; 1_200_000]));
        let mut file = Cursor::new(Vec::new());
        let mut encoder = heifer_tiff::Encoder::new(&mut file, &options);
        for _ in 0..3 {
            encoder.start_page(500, &options.metadata).unwrap();
            encoder.write_rows(&page).unwrap();
        }
        encoder.finish().unwrap();
        file.into_inner()
    }

    #[test]
    fn information_is_read_without_the_pixels() {
        for (big_endian, big_tiff) in [(false, false), (false, true), (true, false), (true, true)] {
            let file = large(big_endian, big_tiff);
            assert!(file.len() > 3_600_000);
            let [info, metadata] = check_reader(&file);
            assert!(info < 64 << 10, "{info} bytes read for the information");
            assert!(
                metadata < 128 << 10,
                "{metadata} bytes read for the metadata"
            );
        }
    }

    /// The offset of the first directory of a little-endian classic file, and its end.
    fn first_directory(file: &[u8]) -> std::ops::Range<usize> {
        let start = u32::from_le_bytes(file[4..8].try_into().unwrap()) as usize;
        let entries = u16::from_le_bytes(file[start..start + 2].try_into().unwrap());
        start..start + 2 + 12 * usize::from(entries) + 4
    }

    #[test]
    fn a_directory_at_the_end_of_a_large_file() {
        let mut file = large(false, false);
        let directory = file[first_directory(&file)].to_vec();
        let end = file.len() as u32;
        file[4..8].copy_from_slice(&end.to_le_bytes());
        file.extend(directory);
        let [info, metadata] = check_reader(&file);
        assert!(info < 64 << 10 && metadata < 128 << 10);
    }

    #[test]
    fn damaged_large_files_give_the_same_information() {
        let file = large(false, false);
        let directory = first_directory(&file);
        // Not the first bytes, without which it is not a TIFF file.
        for at in (4..8).chain(directory.clone()) {
            for value in [0, 1, 0x7F, 0xFF] {
                let mut damaged = file.clone();
                damaged[at] = value;
                check_reader(&damaged);
            }
        }
        for end in (4..file.len()).step_by(150_001).chain(directory) {
            check_reader(&file[..end]);
        }
    }

    /// An image that is too large for the address space, in a file that is not small.
    #[test]
    fn huge_sizes_give_the_same_information() {
        let mut file = large(false, false);
        for entry in first_directory(&file).skip(2).step_by(12) {
            // ImageWidth, ImageLength, RowsPerStrip: as large as they can be. No other tag needs
            // to change if there is a single strip.
            let tag = u16::from_le_bytes([file[entry], file[entry + 1]]);
            if matches!(tag, 256 | 257 | 278) {
                file[entry + 2] = 4;
                file[entry + 8..entry + 12].fill(0xFF);
            }
            if matches!(tag, 273 | 279) {
                // LZW, whose strips may be of any size.
                file[entry + 4..entry + 12].copy_from_slice(&[1, 0, 0, 0, 8, 0, 0, 0]);
            }
            if tag == 259 {
                file[entry + 8] = 5;
            }
        }
        check_reader(&file);
        let error = heifer::read_info(&file).unwrap_err();
        assert!(
            matches!(error, Error::LimitExceeded("image exceeds size limit")),
            "{error}"
        );
    }

    /// Each file of the tests of `heifer-tiff`, with bytes after it for it not to be small.
    #[test]
    fn files_of_other_encoders_give_the_same_information() {
        let files = concat!(env!("CARGO_MANIFEST_DIR"), "/../heifer-tiff/tests/data");
        let mut count = 0;
        for entry in std::fs::read_dir(files).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "tif") {
                let mut file = std::fs::read(&path).unwrap();
                check_reader(&file);
                file.resize(file.len() + (1 << 20), 0);
                heifer::read_info(&file).unwrap();
                let [info, metadata] = check_reader(&file);
                assert!(info < 64 << 10 && metadata < 64 << 10, "{path:?}");
                count += 1;
            }
        }
        assert!(count > 0);
    }

    #[test]
    fn errors_of_the_reader_are_reported() {
        /// Fails for the bytes from an offset on.
        struct Failing<'a>(Cursor<&'a [u8]>, u64);
        impl Read for Failing<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if self.0.position() + buffer.len() as u64 > self.1 {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                self.0.read(buffer)
            }
        }
        impl Seek for Failing<'_> {
            fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
                self.0.seek(to)
            }
        }
        let file = large(false, false);
        for from in [0, 12, 5000] {
            let failing = || Failing(Cursor::new(&file), from);
            #[cfg(feature = "metadata")]
            let errors = vec![
                heifer::read_info_reader(failing()).unwrap_err(),
                heifer::read_metadata_reader(failing()).unwrap_err(),
                heifer::decode_reader(failing()).unwrap_err(),
            ];
            #[cfg(not(feature = "metadata"))]
            let errors = vec![
                heifer::read_info_reader(failing()).unwrap_err(),
                heifer::decode_reader(failing()).unwrap_err(),
            ];
            for error in errors {
                assert!(
                    matches!(&error, heifer::ReadError::Io(e) if e.kind() == std::io::ErrorKind::TimedOut),
                    "{error}"
                );
            }
        }
    }
}
