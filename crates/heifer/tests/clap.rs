//! Pixels that a clean aperture (`clap`) leaves out must not show in those it keeps.
#![cfg(feature = "encoder")]

use heifer::{
    EncodeOptions, Image, MetadataPatch, Options, PreviewOptions, Region, TransformAction,
};
use heifer_isobmff::CleanAperture;
use heifer_isobmff::HeifFile;
use heifer_isobmff::boxes::Property;
use heifer_isobmff::writer::{HeifWriter, ImageSpec};

/// Size of the coded pictures, and the grey pixels of the whole image. The others are red.
const SIZE: u32 = 64;
const GREY: Region = Region::new(16, 32, 80, 64);

/// The 4:2:0 HEIC file of the `SIZE`×`SIZE` tile at `x0`, `y0` of the image.
fn tile(x0: u32, y0: u32, depth: u8) -> Vec<u8> {
    let max = (1u32 << depth) - 1;
    let mut image = Image::filled(SIZE, SIZE, depth, [max as u16; 4]);
    for (i, px) in (0..).zip(image.data.chunks_exact_mut(4)) {
        let (x, y) = (x0 + i % SIZE, y0 + i / SIZE);
        let inside = |v: u32, start: u32, len: u32| (start..start + len).contains(&v);
        if inside(x, GREY.x, GREY.width) && inside(y, GREY.y, GREY.height) {
            px[..3].fill((max / 2) as u16);
        } else {
            px[1..3].fill(0);
        }
    }
    let options = EncodeOptions::new().with_quality(100).with_bit_depth(depth);
    heifer::encode(&image, &options).unwrap()
}

/// A grid of 2×2 tiles.
fn grid(depth: u8) -> Vec<u8> {
    turned_grid(depth, 1)
}

fn turned_grid(depth: u8, orientation: u16) -> Vec<u8> {
    let mut writer = HeifWriter::new();
    let mut ids = Vec::new();
    for i in 0..4 {
        let bytes = tile(i % 2 * SIZE, i / 2 * SIZE, depth);
        let file = HeifFile::parse(&bytes).unwrap();
        let config = file.hevc_config(file.primary_id).unwrap().unwrap().clone();
        let data = file.item_data(file.primary_id).unwrap();
        let mut slices = Vec::new();
        let mut rest = &data[..];
        while let Some((length, tail)) = rest.split_first_chunk() {
            let (slice, tail) = tail.split_at(u32::from_be_bytes(*length) as usize);
            slices.push(slice.to_vec());
            rest = tail;
        }
        let mut spec = ImageSpec::new(SIZE, SIZE, config, &slices);
        spec.hidden = true;
        ids.push(writer.add_image(&spec));
    }
    let grid = writer.add_grid(2, 2, 2 * SIZE, 2 * SIZE, &ids, None, None);
    writer.set_primary(grid);
    writer.add_orientation(grid, orientation);
    writer.finish()
}

/// Exchanges the `clap` and the `irot` of the primary image.
fn swap_turn_and_aperture(bytes: &mut [u8]) {
    let find = |kind: &[u8]| bytes.windows(4).position(|w| w == kind).unwrap();
    let (mut at, ipma) = (find(b"ipco") + 4, find(b"ipma"));
    let (mut clap, mut irot) = (0, 0);
    for index in 0x81.. {
        match &bytes[at + 4..at + 8] {
            b"clap" => clap = index,
            b"irot" => irot = index,
            b"ipma" => break,
            _ => {}
        }
        at += u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    }
    let pair = bytes[ipma..]
        .windows(2)
        .position(|w| w == [clap, irot] || w == [irot, clap]);
    let pair = ipma + pair.unwrap();
    bytes.swap(pair, pair + 1);
}

/// Sets the aperture `kept` of an image of `size`×`size`.
fn clapped(bytes: &[u8], size: u32, kept: Region) -> Vec<u8> {
    let offset = |start: u32, len: u32| (2 * start + len) as i32 - size as i32;
    let patch = MetadataPatch::default().with_clean_aperture(TransformAction::Set(CleanAperture {
        width: (kept.width, 1),
        height: (kept.height, 1),
        horiz_offset: (offset(kept.x, kept.width), 2),
        vert_offset: (offset(kept.y, kept.height), 2),
    }));
    heifer::remux_metadata(bytes, &patch).unwrap()
}

fn check(file: &[u8], kept: Region, depth: u8) {
    let one = Options::new().with_max_threads(1);
    let image = heifer::decode_with_options(file, &one).unwrap();
    assert_eq!((image.width, image.height), (kept.width, kept.height));
    let grey = (1i32 << (depth - 1)) - 1;
    for (i, px) in image.data.chunks_exact(4).enumerate() {
        let far = px[..3].iter().map(|&v| (i32::from(v) - grey).abs()).max();
        let at = (i as u32 % kept.width, i as u32 / kept.width);
        assert!(far.unwrap() <= 8 << (depth - 8), "{px:?} at {at:?}");
    }
    // The other ways to the same pixels.
    let all = Options::new();
    assert_eq!(heifer::decode_with_options(file, &all).unwrap(), image);
    let mut bytes = std::io::Cursor::new(file);
    assert_eq!(heifer::decode_reader(&mut bytes).unwrap(), image);
    if depth == 8 {
        let small = heifer::decode_rgba8(file, &all).unwrap();
        assert!(
            small
                .data
                .iter()
                .zip(&image.data)
                .all(|(&a, &b)| u16::from(a) == b)
        );
    }
    for region in [
        Region::new(0, 0, 5, 5),
        Region::new(kept.width - 7, kept.height - 5, 7, 5),
        Region::new(3, 1, kept.width / 2, kept.height / 2),
    ] {
        for options in [one, all] {
            assert_eq!(
                heifer::decode_region_with_options(file, region, &options).unwrap(),
                image.crop(region.x, region.y, region.width, region.height)
            );
        }
    }
}

#[test]
fn chroma_stops_at_the_aperture() {
    for depth in [8, 10] {
        // Up to the red pixels at the right and bottom, but not at the left and top, where the
        // encoder already blends them into the first chroma sample.
        for (x0, y0) in [(0, 0), (SIZE, 0), (0, SIZE), (SIZE, SIZE)] {
            let (left, top) = ((GREY.x + 8).max(x0) - x0, (GREY.y + 8).max(y0) - y0);
            let right = (GREY.x + GREY.width - x0).min(SIZE);
            let bottom = (GREY.y + GREY.height - y0).min(SIZE);
            let kept = Region::new(left, top, right - left, bottom - top);
            check(&clapped(&tile(x0, y0, depth), SIZE, kept), kept, depth);
        }
        let file = grid(depth);
        let kept = Region::new(24, 40, 72, 56);
        check(&clapped(&file, 2 * SIZE, kept), kept, depth);
        // Odd edges.
        let kept = Region::new(25, 41, 69, 53);
        check(&clapped(&file, 2 * SIZE, kept), kept, depth);
    }
}

/// An aperture that comes after a turn is one that comes before it, elsewhere in the picture.
#[test]
fn apertures_of_a_grid_apply_before_or_after_a_turn() {
    let size = 2 * SIZE;
    let file = turned_grid(8, 6);
    let first = |bytes: &[u8]| {
        let file = HeifFile::parse(bytes).unwrap();
        let mut properties = file.item_properties(file.primary_id).unwrap();
        properties.find_map(|p| match p {
            Property::CleanAperture { .. } => Some("clap"),
            Property::Rotation(_) => Some("irot"),
            _ => None,
        })
    };
    let with = |kept, order| {
        let mut bytes = clapped(&file, size, kept);
        if first(&bytes) != Some(order) {
            swap_turn_and_aperture(&mut bytes);
        }
        assert_eq!(first(&bytes), Some(order));
        bytes
    };
    let whole = heifer::decode(&file).unwrap();
    for kept in [
        Region::new(24, 40, 72, 56),
        Region::new(65, 3, 61, 50),
        Region::new(5, 70, 40, 58),
    ] {
        let after = with(kept, "irot");
        // The same pixels of the picture before its clockwise turn.
        let source = Region::new(kept.y, size - kept.x - kept.width, kept.height, kept.width);
        let before = with(source, "clap");
        let image = whole.crop(kept.x, kept.y, kept.width, kept.height);
        for file in [&after, &before] {
            for threads in [1, 4] {
                let options = Options::new().with_max_threads(threads);
                let decoded = heifer::decode_with_options(file, &options).unwrap();
                // The chroma at the edges depends on which side the aperture is.
                assert_eq!((decoded.width, decoded.height), (kept.width, kept.height));
                let inner = |i: &Image| i.crop(2, 2, kept.width - 4, kept.height - 4);
                assert_eq!(inner(&decoded), inner(&image));
                let region = Region::new(7, 9, 30, 21);
                assert_eq!(
                    heifer::decode_region_with_options(file, region, &options).unwrap(),
                    decoded.crop(region.x, region.y, region.width, region.height)
                );
            }
        }
        let preview = |bytes: &[u8]| {
            heifer::decode_preview_rgba8(bytes, &PreviewOptions::new(32, 32)).unwrap()
        };
        assert_eq!(preview(&after), preview(&before));
    }
}

#[test]
fn empty_clean_apertures_are_rejected_everywhere() {
    let single = tile(0, 0, 8);
    let tiled = grid(8);
    let cases = [
        // Zero width
        CleanAperture {
            width: (0, 1),
            height: (10, 1),
            horiz_offset: (0, 1),
            vert_offset: (0, 1),
        },
        // Fractional rounding to zero
        CleanAperture {
            width: (1, 3),
            height: (1, 3),
            horiz_offset: (0, 1),
            vert_offset: (0, 1),
        },
        // Completely off the right edge
        CleanAperture {
            width: (20, 1),
            height: (20, 1),
            horiz_offset: (500, 1),
            vert_offset: (0, 1),
        },
        // Completely off the left edge
        CleanAperture {
            width: (20, 1),
            height: (20, 1),
            horiz_offset: (-500, 1),
            vert_offset: (0, 1),
        },
        // Completely off the bottom edge
        CleanAperture {
            width: (20, 1),
            height: (20, 1),
            horiz_offset: (0, 1),
            vert_offset: (500, 1),
        },
    ];
    for (kind, base) in [("single", &single), ("grid", &tiled)] {
        for (i, clap) in cases.iter().enumerate() {
            let patch = MetadataPatch::default().with_clean_aperture(TransformAction::Set(*clap));
            let bytes = heifer::remux_metadata(base, &patch).unwrap();
            let err = heifer::read_info(&bytes).unwrap_err();
            assert!(
                matches!(err, heifer::Error::Invalid(_)),
                "{kind} case {i} read_info: {err}"
            );
            assert!(matches!(
                heifer::read_info_reader(std::io::Cursor::new(&bytes)),
                Err(heifer::ReadError::Heif(heifer::Error::Invalid(_)))
            ));
            assert!(matches!(
                heifer::decode(&bytes),
                Err(heifer::Error::Invalid(_))
            ));
            assert!(matches!(
                heifer::decode_reader(std::io::Cursor::new(&bytes)),
                Err(heifer::ReadError::Heif(heifer::Error::Invalid(_)))
            ));
            assert!(matches!(
                heifer::decode_rgba8(&bytes, &Options::new()),
                Err(heifer::Error::Invalid(_))
            ));
            assert!(matches!(
                heifer::decode_srgb(&bytes),
                Err(heifer::Error::Invalid(_))
            ));
            let r = Region::new(0, 0, 8, 8);
            assert!(matches!(
                heifer::decode_region(&bytes, r),
                Err(heifer::Error::Invalid(_))
            ));
            assert!(matches!(
                heifer::decode_reader_region(std::io::Cursor::new(&bytes), r),
                Err(heifer::ReadError::Heif(heifer::Error::Invalid(_)))
            ));
            assert!(matches!(
                heifer::decode_preview_rgba8(&bytes, &heifer::PreviewOptions::new(32, 32)),
                Err(heifer::Error::Invalid(_))
            ));
            assert!(matches!(
                heifer::decode_hdr(&bytes),
                Err(heifer::Error::Invalid(_))
            ));
            #[cfg(feature = "image")]
            assert!(
                heifer::image_crate::HeifDecoder::new(std::io::Cursor::new(&bytes)).is_err(),
                "{kind} case {i} HeifDecoder"
            );
        }

        // User-requested out-of-bounds region on a valid image still clamps to 0x0.
        let full = heifer::decode(base).unwrap();
        let oob = Region::new(full.width + 50, full.height + 50, 16, 16);
        let expected = full.crop(oob.x, oob.y, oob.width, oob.height);
        assert_eq!((expected.width, expected.height), (0, 0));
        assert_eq!(heifer::decode_region(base, oob).unwrap(), expected);
        assert_eq!(
            heifer::decode_reader_region(std::io::Cursor::new(base), oob).unwrap(),
            expected
        );
    }
}
