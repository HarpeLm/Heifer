//! PNG files through the public functions: what each one gives with the `png` feature, and the
//! error without it.

mod support;

use std::time::Duration;

use heifer_png::{EncodeOptions, Frame, Image, SampleData, Samples};
use support::profile;

fn samples(channels: u8, sample: impl Fn(usize) -> u8) -> Samples {
    let data = (0..16 * 12 * usize::from(channels)).map(sample).collect();
    Samples::new(16, 12, channels, SampleData::U8(data))
}

fn rgb() -> Samples {
    samples(3, |i| (i * 7 % 251) as u8)
}

fn still(samples: &Samples, options: &EncodeOptions) -> Vec<u8> {
    heifer_png::encode_samples(samples, options).unwrap()
}

/// Two frames of 16x12 pixels, played three times.
fn animated() -> Vec<u8> {
    let frames = [(3u8, 40), (90, 250)].map(|(gray, delay)| Frame {
        image: Image::filled_samples(16, 12, 8, [gray, 7, 9, 255]),
        delay: Duration::from_millis(delay),
    });
    let mut options = EncodeOptions::default();
    options.plays = 3;
    heifer_png::encode_animation(&frames, &options).unwrap()
}

#[test]
fn every_function_reads_png_or_refuses_it_clearly() {
    let (icc, enabled) = (profile(2.2), cfg!(feature = "png"));
    let file = still(&rgb(), &EncodeOptions::default());
    support::check(&animated(), &icc, "PNG", enabled, true);
    let expected = match enabled {
        true => heifer::FileTypeResult::Supported,
        false => heifer::FileTypeResult::No,
    };
    assert_eq!(heifer::check_file_type(&file), expected);
}

#[cfg(feature = "png")]
mod with_the_feature {
    use super::*;
    use heifer::{DecodeControl, Error, FileKind, FourCC, Options};
    #[cfg(feature = "color")]
    use heifer_png::Cicp;
    #[cfg(feature = "metadata")]
    use heifer_png::{ContentLight, MasteringDisplay};
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    #[cfg(feature = "color")]
    fn with_cicp(primaries: u8, transfer: u8) -> EncodeOptions {
        let mut options = EncodeOptions::default();
        options.metadata.cicp = Some(Cicp {
            primaries,
            transfer,
            matrix: 0,
            full_range: true,
        });
        options
    }

    #[cfg(feature = "color")]
    fn srgb(options: &EncodeOptions) -> Vec<u8> {
        let image = Image::filled_samples(3, 2, 8, [200u8, 40, 90, 255]);
        let file = heifer_png::encode(&image, options).unwrap();
        heifer::decode_srgb(&file).unwrap().to_rgba8()[..3].to_vec()
    }

    #[test]
    fn info_says_what_decoding_gives() {
        let options = EncodeOptions::default();
        let deep = SampleData::U16((0..40).map(|i| i * 1601).collect());
        let files = [
            still(&rgb(), &options),
            // 1 bit per pixel.
            still(&samples(1, |i| (i % 2 * 255) as u8), &options),
            still(&samples(4, |i| (i * 7) as u8), &options),
            still(&Samples::new(5, 4, 2, deep), &options),
            animated(),
        ];
        for (index, file) in files.iter().enumerate() {
            let info = heifer::read_info(file).unwrap();
            let image = heifer::decode(file).unwrap();
            assert_eq!((info.width, info.height), (image.width, image.height));
            assert_eq!(info.bit_depth, image.bit_depth);
            assert_eq!(info.bit_depth, if index == 3 { 16 } else { 8 });
            assert_eq!(info.has_alpha, image.has_alpha);
            assert_eq!(info.has_alpha, matches!(index, 2 | 3));
            assert_eq!(info.has_sequence, index == 4);
            assert_eq!(
                (info.kind, info.kind.mime_type()),
                (FileKind::Png, "image/png")
            );
            assert_eq!(info.item_type, FourCC(*b"PNG "));
            assert_eq!(heifer::read_info_reader(Cursor::new(file)).unwrap(), info);
            assert_eq!(heifer::decode_reader(Cursor::new(file)).unwrap(), image);
            assert_eq!(heifer::decode_all(file).unwrap(), [image]);
        }
    }

    #[test]
    fn animations_are_sequences() {
        let file = animated();
        let info = heifer::read_sequence(&file).unwrap().unwrap();
        let durations: Vec<_> = info.frames.iter().map(|frame| frame.duration).collect();
        assert_eq!(durations, [0.04, 0.25]);
        assert!(info.frames[0].keyframe);
        assert_eq!((info.loop_count, info.repeats_forever), (3, false));

        let mut frames = heifer::decode_sequence(&file).unwrap();
        assert_eq!((frames.len(), frames.size_hint().1), (2, Some(2)));
        let all: Vec<_> = frames.by_ref().map(Result::unwrap).collect();
        assert!(frames.next().is_none());
        assert_eq!([all[0].data[0], all[1].data[0]], [3, 90]);
        let read = heifer::decode_sequence_reader(Cursor::new(&file)).unwrap();
        assert!(read.map(Result::unwrap).eq(all.iter().cloned()));
        for (index, frame) in all.iter().enumerate() {
            assert_eq!(&heifer::decode_sequence_frame(&file, index).unwrap(), frame);
        }
        assert!(heifer::decode_sequence_frame(&file, 2).is_err());
        let file = still(&rgb(), &EncodeOptions::default());
        assert_eq!(heifer::read_sequence(&file).unwrap(), None);
        assert!(heifer::decode_sequence(&file).is_err());
        assert!(heifer::decode_sequence_frame(&file, 0).is_err());
        assert!(heifer::decode_sequence_reader(Cursor::new(&file)).is_err());
    }

    #[test]
    fn sequences_report_their_progress_and_stop() {
        let (file, options) = (animated(), Options::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let own = Arc::clone(&seen);
        let control = DecodeControl::new()
            .with_progress(move |now| own.lock().unwrap().push((now.completed, now.total)));
        let frames = heifer::decode_sequence_with_control(&file, &options, &control).unwrap();
        assert_eq!(frames.map(Result::unwrap).count(), 2);
        heifer::decode_sequence_frame_with_control(&file, 0, &options, &control).unwrap();
        assert_eq!(*seen.lock().unwrap(), [(1, 2), (2, 2), (1, 1)]);

        let mut frames = heifer::decode_sequence_with_control(&file, &options, &control).unwrap();
        let reader = Cursor::new(&file);
        let read = heifer::decode_sequence_reader_with_control(reader, &options, &control);
        let mut read = read.unwrap();
        assert!(frames.next().unwrap().is_ok() && read.next().unwrap().is_ok());
        control.cancel();
        assert!(matches!(frames.next(), Some(Err(Error::Cancelled))));
        assert!(read.next().unwrap().is_err());
        assert!(frames.next().is_none() && read.next().is_none());
        let frame = heifer::decode_sequence_frame_with_control(&file, 0, &options, &control);
        assert!(matches!(frame, Err(Error::Cancelled)));
    }

    /// The file with other data in its first chunk of a name.
    fn with_chunk(mut file: Vec<u8>, name: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let at = file.windows(4).position(|window| window == name).unwrap();
        let end = at + 4 + data.len();
        file[at + 4..end].copy_from_slice(data);
        let crc = !file[at..end].iter().fold(!0u32, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
            })
        });
        file[end..end + 4].copy_from_slice(&crc.to_be_bytes());
        file
    }

    #[test]
    fn the_number_of_frames_is_bounded_by_the_file() {
        let file = with_chunk(animated(), b"acTL", &[127, 255, 255, 255, 0, 0, 0, 3]);
        let mut frames = heifer::decode_sequence(&file).unwrap();
        // Callers make room for them.
        assert!((3..=file.len() / 50).contains(&frames.len()));
        let read = heifer::decode_sequence_reader(Cursor::new(&file)).unwrap();
        assert_eq!(read.len(), frames.len());
        assert!(frames.next().unwrap().is_ok() && frames.next().unwrap().is_ok());
        assert!(matches!(frames.next(), Some(Err(Error::Png(_)))));
        assert!(heifer::read_sequence(&file).is_err());
    }

    #[test]
    fn a_damaged_frame_ends_the_sequence() {
        let mut file = animated();
        let at = file.windows(4).rposition(|name| name == b"fdAT").unwrap();
        file[at + 9] ^= 1;
        let mut frames = heifer::decode_sequence(&file).unwrap();
        assert!(frames.next().unwrap().is_ok());
        assert!(matches!(frames.next(), Some(Err(Error::Png(_)))));
        assert!(frames.next().is_none());
        assert!(heifer::decode(&file).is_ok());
    }

    #[cfg(feature = "color")]
    #[test]
    fn colours_follow_the_code_points_then_the_profile() {
        let coded = [200, 40, 90];
        assert_eq!(srgb(&EncodeOptions::default()), coded);
        assert_eq!(srgb(&with_cicp(1, 13)), coded);
        assert_eq!(srgb(&with_cicp(2, 2)), coded);
        let p3 = srgb(&with_cicp(12, 13));
        // More saturated than the numbers say.
        assert!(p3[0] > 210 && p3[1] < 30, "{p3:?}");

        let mut profiled = EncodeOptions::default();
        profiled.metadata.icc = Some(profile(1.8));
        assert_ne!(srgb(&profiled), coded);
        let mut both = with_cicp(12, 13);
        both.metadata.icc = Some(profile(1.8));
        assert_eq!(srgb(&both), p3);

        // Code points that say nothing, or nothing known, leave the colours to the profile.
        for (primaries, transfer) in [(2, 2), (200, 13), (1, 3)] {
            let mut both = with_cicp(primaries, transfer);
            both.metadata.icc = Some(profile(1.8));
            assert_eq!(srgb(&both), srgb(&profiled), "{primaries} {transfer}");
        }
        // Samples that do not use their whole range would come out with wrong colours.
        let file = still(&rgb(), &with_cicp(12, 13));
        let file = with_chunk(file, b"cICP", &[12, 13, 0, 0]);
        assert!(matches!(
            heifer::decode_srgb(&file),
            Err(Error::Unsupported(_))
        ));

        // Without a matrix for these primaries.
        let file = still(&rgb(), &with_cicp(200, 13));
        assert!(heifer::decode_srgb(&file).is_err());
        let options = Options::default().with_fallback_to_coded_color(true);
        let image = heifer::decode_srgb_with_options(&file, &options).unwrap();
        assert_eq!(image, heifer::decode(&file).unwrap());
    }

    #[cfg(feature = "metadata")]
    #[test]
    fn metadata_have_the_units_of_heif() {
        let mut options = EncodeOptions::default();
        options.metadata.xmp = Some(b"<x/>".to_vec());
        options.metadata.icc = Some(profile(1.8));
        options.metadata.content_light = Some(ContentLight {
            max_content: 10_000_000,
            max_frame_average: 2_004_999,
        });
        options.metadata.mastering_display = Some(MasteringDisplay {
            primaries: [(1, 2), (3, 4), (5, 6)],
            white: (7, 8),
            max_luminance: 9,
            min_luminance: 1,
        });
        let file = still(&rgb(), &options);
        let metadata = heifer::read_metadata(&file).unwrap();
        assert_eq!(metadata.xmp, options.metadata.xmp);
        assert_eq!(metadata.icc_profile, options.metadata.icc);
        let light = metadata.content_light_level.unwrap();
        let levels = (
            light.max_content_light_level,
            light.max_pic_average_light_level,
        );
        assert_eq!(levels, (1000, 200));
        let display = metadata.mastering_display_colour_volume.unwrap();
        assert_eq!(display.display_primaries, [(3, 4), (5, 6), (1, 2)]);
        assert_eq!(display.white_point, (7, 8));
    }

    #[cfg(feature = "metadata")]
    #[test]
    fn metadata_of_a_damaged_image_are_read() {
        let mut options = EncodeOptions::default();
        options.metadata.xmp = Some(b"<x/>".to_vec());
        options.metadata.icc = Some(profile(1.8));
        let file = still(&rgb(), &options);
        let image = file.windows(4).position(|name| name == b"IDAT").unwrap();
        let metadata = heifer::read_metadata(&file[..image - 4]).unwrap();
        assert_eq!(metadata.xmp, options.metadata.xmp);
    }

    #[test]
    fn limits_apply() {
        let file = still(&rgb(), &EncodeOptions::default());
        let decode = |options: Options| heifer::decode_with_options(&file, &options);
        assert!(decode(Options::default().with_max_pixels(16 * 12)).is_ok());
        for options in [
            Options::default().with_max_pixels(16 * 12 - 1),
            Options::default().with_max_memory_bytes(1000),
        ] {
            assert!(matches!(decode(options), Err(Error::LimitExceeded(_))));
        }
    }
}
