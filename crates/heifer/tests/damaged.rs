//! Photos that are truncated or damaged in part, with `DecodeControl::with_damaged_tiles`.
#![cfg(all(feature = "heic", feature = "heic-encoder"))]

use std::io::Cursor;

use heifer::{
    DecodeControl, EncodeOptions, EncodeSpeed, Error, Image, Options, PreviewOptions, Region,
};

const WIDTH: u32 = 2600;
const HEIGHT: u32 = 600;
/// The width of the first two of the three tiles.
const TILE: u32 = 896;
const BLACK: [u8; 4] = [0, 0, 0, 255];

/// A grid without black pixels, and with an alpha plane if `alpha`.
fn grid(alpha: bool) -> Vec<u8> {
    let pixel = |i: u32| {
        let (x, y) = (i % WIDTH, i / WIDTH);
        let a = if alpha { 60 + y / 8 } else { 255 };
        [100 + x / 20, 100 + y / 5, 160, a].map(|v| v as u8)
    };
    let rgba: Vec<u8> = (0..WIDTH * HEIGHT).flat_map(pixel).collect();
    let options = EncodeOptions::new().with_speed(EncodeSpeed::Fastest);
    heifer::encode_rgba8(WIDTH, HEIGHT, &rgba, &options).unwrap()
}

/// The file with the data of `items` going past its end, as in a truncated one. Only cutting it
/// would lose the description of the grid, which our encoder writes last. The tiles are items 1 to
/// 3, and those of the alpha plane 5 to 7.
fn lose(bytes: &[u8], items: &[usize]) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    let iloc = bytes.windows(4).position(|w| w == b"iloc").unwrap();
    for item in items {
        let entry = iloc + 12 + (item - 1) * 14;
        assert_eq!(bytes[entry..entry + 2], (*item as u16).to_be_bytes());
        bytes[entry + 10..entry + 14].copy_from_slice(&0x7FFF_FFFF_u32.to_be_bytes());
    }
    bytes
}

fn control() -> DecodeControl {
    DecodeControl::new().with_damaged_tiles()
}

/// The part of `image` that is lost: the rest is as in `whole`.
fn lost(image: &Image<u8>, whole: &Image<u8>) -> usize {
    assert_eq!((image.width, image.height), (whole.width, whole.height));
    let pixels = image.data.chunks_exact(4).zip(whole.data.chunks_exact(4));
    pixels
        .filter(|(pixel, whole)| {
            assert!(pixel == whole || *pixel == BLACK, "{pixel:?} {whole:?}");
            pixel != whole
        })
        .count()
}

#[test]
fn truncated_grids_keep_their_other_tiles() {
    let bytes = grid(false);
    let whole = heifer::decode_rgba8(&bytes, &Options::new()).unwrap();
    let bytes = &lose(&bytes, &[2]);
    assert!(heifer::decode_rgba8(bytes, &Options::new()).is_err());
    let plain = DecodeControl::new();
    assert!(heifer::decode_rgba8_with_control(bytes, &Options::new(), &plain).is_err());
    assert_eq!(plain.damaged_tiles(), 0);

    for threads in [1, 4] {
        let options = Options::new().with_max_threads(threads);
        let control = control();
        let image = heifer::decode_rgba8_with_control(bytes, &options, &control).unwrap();
        assert_eq!(control.damaged_tiles(), 1);
        assert!(!image.has_alpha);
        assert_eq!(lost(&image, &whole), (TILE * HEIGHT) as usize);

        let read = heifer::decode_reader_rgba8_with_control(Cursor::new(bytes), &options, &control);
        assert_eq!(read.unwrap(), image);
        assert_eq!(control.damaged_tiles(), 2);

        let region = Region::new(100, 50, 2400, 500);
        let part = heifer::decode_region_rgba8_with_control(bytes, region, &options, &control);
        assert_eq!(part.unwrap(), image.crop(100, 50, 2400, 500));
        let preview = PreviewOptions::new(WIDTH, HEIGHT)
            .with_to_srgb(false)
            .with_decode_options(options);
        let small = heifer::decode_preview_rgba8_with_control(bytes, &preview, &control);
        assert_eq!(small.unwrap(), image);
    }
}

#[test]
fn a_lost_alpha_plane_leaves_the_image_opaque() {
    let bytes = grid(true);
    let whole = heifer::decode_rgba8(&bytes, &Options::new()).unwrap();
    assert!(whole.has_alpha);
    for lost in [&[6][..], &[5, 6, 7]] {
        let control = control();
        let bytes = lose(&bytes, lost);
        let image = heifer::decode_rgba8_with_control(&bytes, &Options::new(), &control).unwrap();
        assert!(control.damaged_tiles() > 0);
        let mut opaque = 0;
        for (pixel, whole) in image.data.chunks_exact(4).zip(whole.data.chunks_exact(4)) {
            assert_eq!(pixel[..3], whole[..3]);
            assert!(pixel[3] == whole[3] || pixel[3] == 255);
            opaque += usize::from(pixel[3] != whole[3]);
        }
        let width = if lost.len() == 1 { TILE } else { WIDTH };
        assert_eq!(opaque, (width * HEIGHT) as usize);
    }
}

#[test]
fn whole_files_do_not_change() {
    let bytes = grid(true);
    let control = control();
    let image = heifer::decode_with_control(&bytes, &Options::new(), &control).unwrap();
    assert_eq!(image, heifer::decode(&bytes).unwrap());
    assert_eq!(control.damaged_tiles(), 0);
}

#[test]
fn an_image_without_any_tile_is_an_error() {
    let options = Options::new();
    let bytes = grid(false);
    let nothing = lose(&bytes, &[1, 2, 3]);
    assert!(heifer::decode_rgba8_with_control(&nothing, &options, &control()).is_err());

    let single = heifer::encode_rgba8(64, 64, &[255; 64 * 64 * 4], &EncodeOptions::new()).unwrap();
    let single = &single[..single.len() - 1];
    assert!(heifer::decode_rgba8_with_control(single, &options, &control()).is_err());

    let cancelled = control();
    cancelled.cancel();
    assert!(matches!(
        heifer::decode_rgba8_with_control(&lose(&bytes, &[2]), &options, &cancelled),
        Err(Error::Cancelled)
    ));
    let small = options.with_max_pixels(1000);
    assert!(matches!(
        heifer::decode_rgba8_with_control(&lose(&bytes, &[2]), &small, &control()),
        Err(Error::LimitExceeded(_))
    ));
}
