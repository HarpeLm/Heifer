//! JPEG thumbnails, in files made as Fujifilm and Sony cameras do.

use std::io::Cursor;

use heifer::{
    CleanAperture, Error, Image, MetadataPatch, Options, ReadError, TransformAction,
    remux_item_metadata,
};
use heifer_hevc_enc::encoder::{EncodedPicture, EncoderConfig, Planes, encode_picture};
use heifer_isobmff::ItemId;
use heifer_isobmff::boxes::{Av1Config, ColorInfo, HevcConfig};
use heifer_isobmff::writer::{Av1ImageSpec, HeifWriter, ImageSpec};

/// Size of the photo, as stored.
const PHOTO: (u32, u32) = (384, 256);

/// Reddish on the left and darker below, so that each way to turn it gives other pixels.
fn picture(width: u32, height: u32) -> Image<u8> {
    let pixel = |i: u32| {
        let (x, y) = (i % width, i / width);
        [250 - 200 * x / width, 200 - 150 * y / height, 60, 255].map(|v| v as u8)
    };
    let data = (0..width * height).flat_map(pixel).collect();
    Image::new(width, height, 8, false, data)
}

fn jpeg(width: u32, height: u32) -> Vec<u8> {
    let mut options = heifer_jpeg::EncodeOptions::default();
    options.quality = 95;
    options.sampling = heifer_jpeg::ChromaSampling::Yuv444;
    let image = picture(width, height);
    let wide = Image::new(
        width,
        height,
        8,
        false,
        image.data.into_iter().map(u16::from).collect(),
    );
    heifer_jpeg::encode(&wide, &options).unwrap()
}

fn grey(width: u32, height: u32) -> EncodedPicture {
    let y = vec![120; (width * height) as usize];
    let chroma = vec![128; y.len() / 4];
    let planes = Planes {
        y: &y,
        chroma: Some((&chroma, &chroma)),
    };
    encode_picture(width, height, planes, &EncoderConfig::default()).unwrap()
}

fn spec(picture: &EncodedPicture) -> ImageSpec<'_> {
    let config = HevcConfig::new(
        picture.profile_idc,
        picture.level_idc,
        picture.chroma_format,
        8,
        picture.parameter_sets.clone(),
    );
    ImageSpec::new(picture.width, picture.height, config, &picture.slices)
}

/// Its size in the file, its data and its colours.
type Jpeg = ((u32, u32), Vec<u8>, Option<ColorInfo>);

/// A photo with an HEVC thumbnail of each size of `hevc`, and JPEG ones.
fn file(hevc: &[(u32, u32)], jpegs: &[Jpeg]) -> (Vec<u8>, ItemId, Vec<ItemId>) {
    let mut writer = HeifWriter::new();
    let photo = writer.add_image(&spec(&grey(PHOTO.0, PHOTO.1)));
    for &(width, height) in hevc {
        let picture = grey(width, height);
        let mut spec = spec(&picture);
        spec.hidden = true;
        let id = writer.add_image(&spec);
        writer.add_reference(*b"thmb", id, &[photo]);
    }
    let config = Av1Config::new(0, 0, 8, false, true, true, Vec::new());
    let mut ids = Vec::new();
    for ((width, height), data, colour) in jpegs {
        // The writer has no JPEG items: these are AV1 ones under another name.
        let mut spec = Av1ImageSpec::new(*width, *height, config.clone(), data);
        spec.color = colour.clone();
        spec.hidden = true;
        let id = writer.add_av1_image(&spec);
        writer.add_reference(*b"thmb", id, &[photo]);
        ids.push(id);
    }
    writer.set_primary(photo);
    let mut bytes = writer.finish();
    let end = bytes.windows(4).position(|w| w == b"mdat").unwrap();
    for at in 0..end {
        if bytes[at..].starts_with(b"av01") {
            bytes[at..at + 4].copy_from_slice(b"jpeg");
        }
    }
    (bytes, photo, ids)
}

/// The thumbnail, which has to be the same from each function.
fn thumbnail(bytes: &[u8]) -> Image<u8> {
    let options = Options::new();
    let image = heifer::decode_thumbnail_srgb_rgba8(bytes, &options)
        .unwrap()
        .unwrap();
    let read = heifer::decode_thumbnail_reader_srgb_rgba8(Cursor::new(bytes), &options);
    assert!(read.unwrap().unwrap() == image);
    let viewer = heifer::Viewer::open(bytes.to_vec()).unwrap();
    assert!(viewer.thumbnail().unwrap().unwrap() == image);
    image
}

fn assert_close(image: &Image<u8>, expected: &Image<u8>) {
    let size = |image: &Image<u8>| (image.width, image.height);
    assert_eq!(size(image), size(expected));
    let far = |(a, b): (&u8, &u8)| a.abs_diff(*b) > 6;
    assert!(!image.data.iter().zip(&expected.data).any(far));
}

fn plain(size: (u32, u32)) -> Jpeg {
    (size, jpeg(size.0, size.1), None)
}

#[test]
fn the_smallest_with_the_shape_of_the_photo_is_used() {
    // As Fujifilm writes them: only the first has no black bars.
    let (bytes, ..) = file(&[], &[plain((192, 128)), plain((64, 48)), plain((16, 12))]);
    assert_close(&thumbnail(&bytes), &picture(192, 128));
    let (bytes, ..) = file(&[], &[plain((192, 128)), plain((96, 64)), plain((64, 48))]);
    assert_close(&thumbnail(&bytes), &picture(96, 64));
    // Without any of that shape.
    let (bytes, ..) = file(&[], &[plain((64, 48)), plain((16, 12))]);
    assert_close(&thumbnail(&bytes), &picture(16, 12));

    let wide = heifer::decode_thumbnail(&bytes).unwrap().unwrap();
    let read = heifer::decode_thumbnail_reader(Cursor::new(&bytes));
    assert!(read.unwrap().unwrap() == wide);
    assert_eq!(wide.bit_depth, 8);
    assert!(wide.to_rgba8() == thumbnail(&bytes).data);
}

#[test]
fn others_are_used_first() {
    let (bytes, ..) = file(&[(192, 128)], &[plain((96, 64))]);
    let image = thumbnail(&bytes);
    assert_eq!((image.width, image.height), (192, 128));
    assert!(image.data[0].abs_diff(120) < 3, "not the grey one");
}

#[test]
fn thumbnails_turn_with_the_photo() {
    let (bytes, photo, ids) = file(&[], &[plain((96, 64))]);
    let turns = |quarters| MetadataPatch::new().with_rotation(TransformAction::Set(quarters));
    let turned = |bytes: &[u8], id, patch| remux_item_metadata(bytes, id, &patch).unwrap();
    let stored = picture(96, 64);
    let at = |x: u32, y: u32| ((y * 96 + x) * 4) as usize;
    let expected = |width, height, from: &dyn Fn(u32, u32) -> usize| {
        let pixel = |i: u32| {
            let at = from(i % width, i / width);
            stored.data[at..at + 4].to_vec()
        };
        let data = (0..width * height).flat_map(pixel).collect();
        Image::new(width, height, 8, false, data)
    };

    // A quarter turn anticlockwise.
    let left = turned(&bytes, photo, turns(1));
    let on_its_side = expected(64, 96, &|x, y| at(95 - y, x));
    assert_close(&thumbnail(&left), &on_its_side);
    let info = heifer::read_info(&left).unwrap();
    assert_eq!((info.width, info.height), (PHOTO.1, PHOTO.0));

    let mirror = MetadataPatch::new().with_mirror(TransformAction::Set(false));
    let mirrored = turned(&bytes, photo, mirror);
    assert_close(
        &thumbnail(&mirrored),
        &expected(96, 64, &|x, y| at(95 - x, y)),
    );

    // The crop of the photo is not that of the thumbnail.
    let aperture = CleanAperture {
        width: (200, 1),
        height: (200, 1),
        horiz_offset: (0, 1),
        vert_offset: (0, 1),
    };
    let cropped = MetadataPatch::new().with_clean_aperture(TransformAction::Set(aperture));
    assert_close(&thumbnail(&turned(&bytes, photo, cropped)), &stored);

    // A thumbnail that tells its own rotation is not turned again.
    let both = turned(&left, ids[0], turns(2));
    let upside_down = expected(96, 64, &|x, y| at(95 - x, 63 - y));
    assert_close(&thumbnail(&both), &upside_down);

    // Nor is one that is already upright.
    let (bytes, photo, _) = file(&[], &[plain((64, 96))]);
    let left = turned(&bytes, photo, turns(1));
    assert_close(&thumbnail(&left), &picture(64, 96));
}

#[test]
fn the_colours_of_the_thumbnail_are_its_own() {
    let colour = |primaries, transfer| ColorInfo::Nclx {
        primaries,
        transfer,
        matrix: 6,
        full_range: true,
    };
    let (_, data, _) = plain((96, 64));
    let srgb = ((96, 64), data.clone(), Some(colour(1, 13)));
    let (bytes, ..) = file(&[], &[srgb]);
    assert_close(&thumbnail(&bytes), &picture(96, 64));
    // Display P3: its red is more vivid than that of sRGB.
    let (bytes, ..) = file(&[], &[((96, 64), data, Some(colour(12, 13)))]);
    let image = thumbnail(&bytes);
    let stored = heifer::decode_thumbnail(&bytes).unwrap().unwrap();
    assert!(stored.to_rgba8() == thumbnail(&file(&[], &[plain((96, 64))]).0).data);
    assert!(image.data[0] > picture(96, 64).data[0]);
}

#[test]
fn damaged_and_large_ones_are_errors() {
    let (size, data, _) = plain((96, 64));
    let cut = data[..data.len() / 2].to_vec();
    let (bytes, ..) = file(&[], &[(size, cut, None)]);
    assert!(matches!(
        heifer::decode_thumbnail(&bytes),
        Err(Error::Jpeg(_))
    ));
    let read = heifer::decode_thumbnail_reader(Cursor::new(&bytes));
    assert!(matches!(read, Err(ReadError::Heif(Error::Jpeg(_)))));

    // The size in the JPEG data counts, not the one that the file tells.
    let (bytes, ..) = file(&[], &[((12, 8), data, None)]);
    for options in [
        Options::new().with_max_pixels(96 * 64 - 1),
        Options::new().with_max_memory_bytes(96 * 64 * 4),
    ] {
        let refused = heifer::decode_thumbnail_srgb_rgba8(&bytes, &options);
        assert!(matches!(refused, Err(Error::LimitExceeded(_))));
    }
    let options = Options::new().with_max_pixels(96 * 64);
    assert!(heifer::decode_thumbnail_srgb_rgba8(&bytes, &options).is_ok());
}
