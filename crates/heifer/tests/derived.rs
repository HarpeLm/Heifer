//! Grids, overlays and alpha planes in the layouts that other encoders write: every way to decode
//! them must give the same pixels.

use std::io::{Cursor, Read, Seek, SeekFrom};

use heifer::{
    Error, Image, MetadataPatch, Options, PreviewOptions, Region, TransformAction,
    remux_item_metadata,
};
use heifer_hevc_enc::encoder::{EncodedPicture, EncoderConfig, Planes, encode_picture};
use heifer_isobmff::boxes::{ColorInfo, HevcConfig};
use heifer_isobmff::writer::{ALPHA_URN, HeifWriter, ImageSpec};
use heifer_isobmff::{CleanAperture, ItemId};

/// Size of the images, made of 2×2 tiles or of one picture.
const W: u32 = 128;
const H: u32 = 96;
const TILE: (u32, u32) = (W / 2, H / 2);

fn luma(x: u32, y: u32) -> u8 {
    (40 + x + y / 2) as u8
}

fn alpha(x: u32, y: u32) -> u8 {
    (250 - x - y) as u8
}

/// The part of `size` at `at` of a grey image, with neutral chroma, or none for an alpha plane.
fn picture(at: (u32, u32), size: (u32, u32), plane: bool, value: fn(u32, u32) -> u8) -> Picture {
    let y: Vec<u8> = (0..size.0 * size.1)
        .map(|i| value(at.0 + i % size.0, at.1 + i / size.0))
        .collect();
    let chroma = vec![128; y.len() / 4];
    let planes = Planes {
        y: &y,
        chroma: (!plane).then_some((&chroma, &chroma)),
    };
    let config = EncoderConfig::default().with_qp(4);
    let picture = encode_picture(size.0, size.1, planes, &config).unwrap();
    Picture { picture, plane }
}

struct Picture {
    picture: EncodedPicture,
    plane: bool,
}

impl Picture {
    fn spec(&self) -> ImageSpec<'_> {
        let p = &self.picture;
        let sets = p.parameter_sets.clone();
        let config = HevcConfig::new(p.profile_idc, p.level_idc, p.chroma_format, 8, sets);
        let mut spec = ImageSpec::new(p.width, p.height, config, &p.slices);
        spec.auxiliary_type = self.plane.then_some(ALPHA_URN);
        spec.hidden = self.plane;
        spec
    }
}

/// The four tiles of the image or of its alpha plane.
fn tiles(plane: bool) -> Vec<Picture> {
    let value = if plane { alpha } else { luma };
    [(0, 0), (TILE.0, 0), (0, TILE.1), TILE]
        .map(|at| picture(at, TILE, plane, value))
        .into()
}

fn add_tiles(writer: &mut HeifWriter, tiles: &[Picture]) -> Vec<ItemId> {
    let mut add = |tile: &Picture| {
        let mut spec = tile.spec();
        spec.auxiliary_type = None;
        spec.hidden = true;
        writer.add_image(&spec)
    };
    tiles.iter().map(&mut add).collect()
}

/// A grid whose alpha plane is a grid too, as Apple writes them, and both items.
fn grid_with_alpha() -> (Vec<u8>, ItemId, ItemId) {
    let mut writer = HeifWriter::new();
    let colour = add_tiles(&mut writer, &tiles(false));
    let plane = add_tiles(&mut writer, &tiles(true));
    let grid = writer.add_grid(2, 2, W, H, &colour, None, None);
    let plane = writer.add_grid(2, 2, W, H, &plane, None, Some(ALPHA_URN));
    writer.add_reference(*b"auxl", plane, &[grid]);
    writer.set_primary(grid);
    (writer.finish(), grid, plane)
}

fn turned(bytes: &[u8], id: ItemId, quarters: u8) -> Vec<u8> {
    let patch = MetadataPatch::new().with_rotation(TransformAction::Set(quarters));
    remux_item_metadata(bytes, id, &patch).unwrap()
}

/// Exchanges left and right.
fn mirrored(bytes: &[u8], id: ItemId) -> Vec<u8> {
    let patch = MetadataPatch::new().with_mirror(TransformAction::Set(false));
    remux_item_metadata(bytes, id, &patch).unwrap()
}

fn cropped(bytes: &[u8], id: ItemId, size: (u32, u32), kept: Region) -> Vec<u8> {
    // From the centre of the image to that of the aperture, in halves of a pixel.
    let offset = |at: u32, kept: u32, size: u32| (2 * at + kept) as i32 - size as i32;
    let aperture = CleanAperture {
        width: (kept.width, 1),
        height: (kept.height, 1),
        horiz_offset: (offset(kept.x, kept.width, size.0), 2),
        vert_offset: (offset(kept.y, kept.height, size.1), 2),
    };
    let patch = MetadataPatch::new().with_clean_aperture(TransformAction::Set(aperture));
    remux_item_metadata(bytes, id, &patch).unwrap()
}

/// Decodes a file in every way, and checks that all give the same pixels.
fn decode(bytes: &[u8]) -> Image<u8> {
    let options = Options::new();
    let image = heifer::decode_rgba8(bytes, &options).unwrap();
    let info = heifer::read_info(bytes).unwrap();
    assert_eq!((info.width, info.height), (image.width, image.height));
    assert_eq!(info.has_alpha, image.has_alpha);

    let wide = heifer::decode(bytes).unwrap();
    assert!(
        wide.data
            .iter()
            .zip(&image.data)
            .all(|(a, b)| *a == u16::from(*b))
    );
    let read = heifer::decode_reader_rgba8(Cursor::new(bytes), &options).unwrap();
    assert!(read.data == image.data, "reader");

    #[cfg(feature = "image")]
    {
        let decoder = heifer::image_crate::HeifDecoder::new(Cursor::new(bytes)).unwrap();
        let bridge = image::DynamicImage::from_decoder(decoder).unwrap();
        assert!(bridge.to_rgba8().as_raw() == &image.data, "image crate");
    }

    let regions = [(20, 30, 50, 41), (0, 0, 9, 9)].map(|(x, y, w, h)| Region::new(x, y, w, h));
    for r in regions {
        let kept = image.crop(r.x, r.y, r.width, r.height);
        let part = heifer::decode_region_rgba8(bytes, r, &options).unwrap();
        assert!(part.data == kept.data, "region");
        let read = heifer::decode_reader_region_rgba8(Cursor::new(bytes), r, &options).unwrap();
        assert!(read.data == kept.data, "region of a reader");
    }

    for threads in [1, 3] {
        // A quarter of the size: each pixel is the average of 16.
        let options = options.with_max_threads(threads);
        let preview = PreviewOptions::new(image.width / 4, image.height / 4)
            .with_decode_options(options)
            .with_to_srgb(false);
        let preview = heifer::decode_preview_rgba8(bytes, &preview).unwrap();
        assert_eq!(preview.has_alpha, image.has_alpha);
        for (i, sample) in preview.data.iter().enumerate() {
            let (x, y) = (
                i / 4 % preview.width as usize,
                i / 4 / preview.width as usize,
            );
            let at = |k: usize| (y * 4 + k / 4) * image.width as usize + x * 4 + k % 4;
            let sum: u32 = (0..16)
                .map(|k| u32::from(image.data[at(k) * 4 + i % 4]))
                .sum();
            assert!((sum / 16).abs_diff(u32::from(*sample)) <= 1, "preview");
        }
    }
    image
}

/// Checks the pixels of an image, given the place in the picture that each one comes from.
fn check(
    image: &Image<u8>,
    size: (u32, u32),
    alpha: fn(u32, u32) -> u8,
    from: impl Fn(u32, u32) -> (u32, u32),
) {
    assert_eq!((image.width, image.height), size);
    for (i, pixel) in (0..).zip(image.data.chunks_exact(4)) {
        let (x, y) = (i % size.0, i / size.0);
        let (sx, sy) = from(x, y);
        let (l, a) = (luma(sx, sy), alpha(sx, sy));
        let near = |a: u8, b: u8| a.abs_diff(b) <= 4;
        assert!(
            pixel[..3].iter().all(|&c| near(c, l)) && near(pixel[3], a),
            "{pixel:?} at {x}, {y} instead of {l}, {a}"
        );
    }
}

fn opaque(_: u32, _: u32) -> u8 {
    255
}

/// Apple turns the alpha grid like the image: turning it again with the image was wrong. A plane
/// without transforms of its own turns with the image.
#[test]
fn alpha_plane_is_turned_once() {
    let (bytes, grid, plane) = grid_with_alpha();
    for own in [true, false] {
        let apply = |f: &dyn Fn(&[u8], ItemId) -> Vec<u8>| {
            let bytes = f(&bytes, grid);
            decode(&if own { f(&bytes, plane) } else { bytes })
        };
        for quarters in 0..4 {
            let image = apply(&|bytes, id| turned(bytes, id, quarters));
            match quarters {
                0 => check(&image, (W, H), alpha, |x, y| (x, y)),
                1 => check(&image, (H, W), alpha, |x, y| (W - 1 - y, x)),
                2 => check(&image, (W, H), alpha, |x, y| (W - 1 - x, H - 1 - y)),
                _ => check(&image, (H, W), alpha, |x, y| (y, H - 1 - x)),
            }
        }
        let image = apply(&mirrored);
        check(&image, (W, H), alpha, |x, y| (W - 1 - x, y));
        let kept = Region::new(18, 10, 88, 80);
        let image = apply(&|bytes, id| cropped(bytes, id, (W, H), kept));
        check(&image, (88, 80), alpha, |x, y| (x + 18, y + 10));
    }
}

/// `heif-enc` gives each tile its own alpha plane.
#[test]
fn tiles_keep_their_alpha() {
    let mut writer = HeifWriter::new();
    let colour = add_tiles(&mut writer, &tiles(false));
    for (tile, plane) in colour.iter().zip(&tiles(true)) {
        writer.add_alpha(*tile, &plane.spec());
    }
    let grid = writer.add_grid(2, 2, W, H, &colour, None, None);
    let bytes = writer.finish();
    check(&decode(&bytes), (W, H), alpha, |x, y| (x, y));
    let image = decode(&turned(&bytes, grid, 1));
    check(&image, (H, W), alpha, |x, y| (W - 1 - y, x));
}

/// An alpha plane of another size is scaled to the image.
#[test]
fn alpha_plane_of_another_size_is_scaled() {
    let whole = picture((0, 0), (W, H), false, luma);
    let half = picture((0, 0), TILE, true, |x, y| alpha(2 * x, 2 * y));
    let double = picture((0, 0), (2 * W, 2 * H), true, |x, y| alpha(x / 2, y / 2));
    for plane in [&half, &double] {
        let mut writer = HeifWriter::new();
        let image = writer.add_image(&whole.spec());
        writer.add_alpha(image, &plane.spec());
        let single = writer.finish();
        check(&decode(&single), (W, H), alpha, |x, y| (x, y));

        let mut writer = HeifWriter::new();
        let colour = add_tiles(&mut writer, &tiles(false));
        let grid = writer.add_grid(2, 2, W, H, &colour, None, None);
        writer.add_alpha(grid, &plane.spec());
        let grid = writer.finish();
        check(&decode(&grid), (W, H), alpha, |x, y| (x, y));
    }
}

/// The alpha plane of a coded image can be a derived image.
#[test]
fn alpha_plane_can_be_a_grid() {
    let whole = picture((0, 0), (W, H), false, luma);
    let mut writer = HeifWriter::new();
    let plane = add_tiles(&mut writer, &tiles(true));
    let plane = writer.add_grid(2, 2, W, H, &plane, None, Some(ALPHA_URN));
    let image = writer.add_image(&whole.spec());
    writer.add_reference(*b"auxl", plane, &[image]);
    writer.set_primary(image);
    check(&decode(&writer.finish()), (W, H), alpha, |x, y| (x, y));
}

fn nclx(primaries: u16, transfer: u16, matrix: u16, full_range: bool) -> Option<ColorInfo> {
    Some(ColorInfo::Nclx {
        primaries,
        transfer,
        matrix,
        full_range,
    })
}

/// A red picture with the matrix `coded` in its stream, and `color` in the file.
fn red(coded: u8, color: Option<ColorInfo>, grid: Option<ColorInfo>) -> Vec<u8> {
    let (y, cb, cr) = (vec![90; 64 * 64], vec![100; 32 * 32], vec![220; 32 * 32]);
    let planes = Planes {
        y: &y,
        chroma: Some((&cb, &cr)),
    };
    let config = EncoderConfig::default().with_colour((1, 13, coded));
    let picture = encode_picture(64, 64, planes, &config).unwrap();
    let picture = Picture {
        picture,
        plane: false,
    };
    let mut spec = picture.spec();
    spec.color = color;
    let mut writer = HeifWriter::new();
    let tile = writer.add_image(&spec);
    if let Some(grid) = &grid {
        writer.add_grid(1, 1, 64, 64, &[tile], Some(grid), None);
    }
    writer.finish()
}

/// An `nclx` that says nothing leaves the matrix of the stream.
#[test]
fn unspecified_matrix_is_that_of_the_stream() {
    let first = |bytes: Vec<u8>| decode_red(&bytes);
    assert_ne!(first(red(1, None, None)), first(red(6, None, None)));
    for matrix in [1, 6] {
        let unspecified = red(matrix, nclx(2, 2, 2, true), None);
        assert_eq!(first(unspecified), first(red(matrix, None, None)));
    }
}

/// The first pixel of a file of [`red`].
fn decode_red(bytes: &[u8]) -> [u8; 4] {
    let image = heifer::decode_srgb_rgba8(bytes, &Options::new()).unwrap();
    image.data[..4].try_into().unwrap()
}

/// Matrix 0 is for 4:4:4 pictures: with subsampled chroma, the samples are not RGB. Primaries 0
/// say nothing either.
#[test]
fn matrix_0_with_subsampled_chroma_is_unspecified() {
    let zero = red(6, nclx(0, 0, 0, true), None);
    assert_eq!(decode_red(&zero), decode_red(&red(6, None, None)));
}

/// The colours of a grid are those of its tiles, unless these have their own.
#[test]
fn tiles_take_the_colours_of_their_grid() {
    let bt709 = || nclx(1, 13, 1, true);
    let bt601 = || nclx(1, 13, 6, true);
    let expected = decode_red(&red(6, bt709(), None));
    assert_ne!(expected, decode_red(&red(6, bt601(), None)));
    // Unspecified in the stream.
    assert_eq!(decode_red(&red(2, None, bt709())), expected);
    assert_eq!(decode_red(&red(2, bt709(), bt601())), expected);
    let source = red(2, None, bt709());
    let image = heifer::decode_rgba8(&source, &Options::new()).unwrap();
    let region = heifer::decode_region_rgba8(&source, Region::new(0, 0, 8, 8), &Options::new());
    assert_eq!(region.unwrap().data[..4], image.data[..4]);
}

/// Tiles count for their size once cropped and turned.
#[test]
fn tiles_can_be_cropped_and_turned() {
    // Tiles of 64×48 inside larger pictures, then pictures of 48×64 to turn.
    let larger = [(0, 0), (TILE.0, 0), (0, TILE.1), TILE]
        .map(|at| picture(at, (TILE.0 + 16, TILE.1 + 16), false, luma));
    let sideways = [(0, 0), (TILE.0, 0), (0, TILE.1), TILE].map(|(x0, y0)| {
        let y: Vec<u8> = (0..TILE.0 * TILE.1)
            .map(|i| (i % TILE.1, i / TILE.1))
            .map(|(x, y)| luma(x0 + y, y0 + TILE.1 - 1 - x))
            .collect();
        let chroma = vec![128; y.len() / 4];
        let planes = Planes {
            y: &y,
            chroma: Some((&chroma, &chroma)),
        };
        let config = EncoderConfig::default().with_qp(4);
        let picture = encode_picture(TILE.1, TILE.0, planes, &config).unwrap();
        Picture {
            picture,
            plane: false,
        }
    });
    for (pictures, crop) in [(&larger, true), (&sideways, false)] {
        let mut writer = HeifWriter::new();
        let ids = add_tiles(&mut writer, pictures);
        writer.add_grid(2, 2, W, H, &ids, None, None);
        let mut bytes = writer.finish();
        for id in ids {
            bytes = if crop {
                let size = (TILE.0 + 16, TILE.1 + 16);
                cropped(&bytes, id, size, Region::new(0, 0, TILE.0, TILE.1))
            } else {
                turned(&bytes, id, 1)
            };
        }
        check(&decode(&bytes), (W, H), opaque, |x, y| (x, y));
    }
}

/// Tiles of several sizes are an error: a larger one used to show its top left part.
#[test]
fn tiles_of_several_sizes_are_rejected() {
    let mut pictures = tiles(false);
    pictures[3] = picture(TILE, (TILE.0 + 16, TILE.1 + 16), false, luma);
    let mut writer = HeifWriter::new();
    let ids = add_tiles(&mut writer, &pictures);
    writer.add_grid(2, 2, W, H, &ids, None, None);
    let bytes = writer.finish();
    let options = Options::new();
    assert!(heifer::decode_rgba8(&bytes, &options).is_err());
    assert!(heifer::decode_reader_rgba8(Cursor::new(&bytes), &options).is_err());
    assert!(heifer::decode_preview_rgba8(&bytes, &PreviewOptions::new(9, 9)).is_err());
}

/// Counts the bytes read.
struct Counted<'a>(Cursor<&'a [u8]>, usize);

impl Read for Counted<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.0.read(buf)?;
        self.1 += read;
        Ok(read)
    }
}

impl Seek for Counted<'_> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.0.seek(to)
    }
}

/// A part or a preview of a grid with alpha takes a few tiles, not the whole image, and reading
/// one skips the others.
#[test]
fn parts_of_a_grid_with_alpha_stay_within_tight_limits() {
    let (bytes, ..) = grid_with_alpha();
    let tight = Options::new().with_max_pixels(u64::from(W * H / 2));
    let limit = heifer::decode_rgba8(&bytes, &tight).unwrap_err();
    assert!(matches!(limit, Error::LimitExceeded(_)), "{limit}");
    let region = Region::new(4, 4, 20, 20);
    let part = heifer::decode_region_rgba8(&bytes, region, &tight).unwrap();
    assert!(part.has_alpha);
    let options = PreviewOptions::new(32, 24).with_decode_options(tight);
    assert!(
        heifer::decode_preview_rgba8(&bytes, &options)
            .unwrap()
            .has_alpha
    );

    let mut reader = Counted(Cursor::new(&bytes), 0);
    let read = heifer::decode_reader_region_rgba8(&mut reader, region, &tight).unwrap();
    assert!(read.data == part.data);
    let mut whole = Counted(Cursor::new(&bytes), 0);
    heifer::decode_reader_rgba8(&mut whole, &Options::new()).unwrap();
    assert!(reader.1 < whole.1, "{} of {}", reader.1, whole.1);
}

/// Many images that share one tile: their sum is refused before the first one is decoded.
#[test]
fn all_images_of_a_file_share_the_limits() {
    let tile = picture((0, 0), TILE, false, luma);
    let mut writer = HeifWriter::new();
    let ids = add_tiles(&mut writer, std::slice::from_ref(&tile));
    for _ in 0..8 {
        writer.add_grid(2, 2, W, H, &[ids[0]; 4], None, None);
    }
    let bytes = writer.finish();
    let decode = |images: u64| {
        let options = Options::new().with_max_memory_bytes(images * u64::from(W * H) * 8);
        heifer::decode_all_with_options(&bytes, &options)
    };
    assert_eq!(decode(9).unwrap().len(), 8);
    let limit = decode(7).unwrap_err();
    assert!(matches!(limit, Error::LimitExceeded(_)), "{limit}");
}

/// A budget counts what is held together: the image, and the layers of an overlay.
#[test]
fn memory_budget_is_that_of_the_buffers() {
    let whole = picture((0, 0), (W, H), false, luma);
    let mut writer = HeifWriter::new();
    let image = writer.add_image(&whole.spec());
    let decodes = |bytes: &[u8], images: u64| {
        let budget = |bytes| Options::new().with_max_memory_bytes(bytes);
        let size = images * u64::from(W * H) * 4;
        let limit = heifer::decode_rgba8(bytes, &budget(size - 1)).unwrap_err();
        assert!(matches!(limit, Error::LimitExceeded(_)), "{limit}");
        assert!(heifer::decode_rgba8(bytes, &budget(size)).is_ok());
    };
    let single = {
        let mut writer = HeifWriter::new();
        writer.add_image(&whole.spec());
        writer.finish()
    };
    decodes(&single, 1);
    // Turning needs the image before and after.
    decodes(&turned(&single, 1, 1), 2);
    writer.add_overlay(W, H, [0; 4], &[(image, 0, 0)], None);
    decodes(&writer.finish(), 2);
}

/// An `iden` image, here made from an Exif item, has the alpha plane of its source.
#[test]
fn identity_images_keep_the_alpha_of_their_source() {
    let whole = picture((0, 0), (W, H), false, luma);
    let plane = picture((0, 0), (W, H), true, alpha);
    let mut writer = HeifWriter::new();
    let image = writer.add_image(&whole.spec());
    writer.add_alpha(image, &plane.spec());
    let id = writer.add_exif(image, &[]);
    writer.add_reference(*b"dimg", id, &[image]);
    writer.set_primary(id);
    let mut bytes = writer.finish();
    let at = bytes.windows(4).position(|t| t == b"Exif").unwrap();
    bytes[at..at + 4].copy_from_slice(b"iden");
    check(&decode(&bytes), (W, H), alpha, |x, y| (x, y));
}

/// Nested 2×1 grid (256×128) of 2×2 64×64 tiles: regional decoding must keep sibling sub-grid
/// descriptors available while still reading fewer bytes than a full decode.
#[test]
fn nested_grid_region_reader_matches_slice_and_skips_other_subgrid() {
    let make_subgrid = |writer: &mut HeifWriter, x_off: u32| {
        let mut tile_ids = Vec::new();
        for (tx, ty) in [(0, 0), (64, 0), (0, 64), (64, 64)] {
            let p = picture((x_off + tx, ty), (64, 64), false, luma);
            let mut spec = p.spec();
            spec.hidden = true;
            tile_ids.push(writer.add_image(&spec));
        }
        writer.add_hidden_grid(2, 2, 128, 128, &tile_ids, None)
    };
    let build = |with_alpha: bool, with_tmap: bool| {
        fn alpha_wide(x: u32, y: u32) -> u8 {
            250u8.saturating_sub((x / 2 + y / 2) as u8)
        }
        let mut writer = HeifWriter::new();
        let left = make_subgrid(&mut writer, 0);
        let right = make_subgrid(&mut writer, 128);
        let outer = writer.add_grid(1, 2, 256, 128, &[left, right], None, None);
        if with_alpha {
            let a = picture((0, 0), (256, 128), true, alpha_wide);
            writer.add_alpha(outer, &a.spec());
        }
        if with_tmap {
            let map = picture((0, 0), (128, 64), true, alpha_wide);
            let map_id = writer.add_image(&map.spec());
            let mut payload = Vec::with_capacity(62);
            payload.push(0); // tmap version
            payload.extend_from_slice(&0u16.to_be_bytes()); // min metadata version
            payload.extend_from_slice(&0u16.to_be_bytes()); // writer version
            payload.push(0x40); // single channel, use_base_color_space
            payload.extend_from_slice(&0u32.to_be_bytes()); // base headroom 0/1
            payload.extend_from_slice(&1u32.to_be_bytes());
            payload.extend_from_slice(&2u32.to_be_bytes()); // alternate headroom 2/1
            payload.extend_from_slice(&1u32.to_be_bytes());
            payload.extend_from_slice(&0i32.to_be_bytes()); // min 0/1
            payload.extend_from_slice(&1u32.to_be_bytes());
            payload.extend_from_slice(&2i32.to_be_bytes()); // max 2/1
            payload.extend_from_slice(&1u32.to_be_bytes());
            payload.extend_from_slice(&1u32.to_be_bytes()); // gamma 1/1
            payload.extend_from_slice(&1u32.to_be_bytes());
            payload.extend_from_slice(&0i32.to_be_bytes()); // base offset 0/1
            payload.extend_from_slice(&1u32.to_be_bytes());
            payload.extend_from_slice(&0i32.to_be_bytes()); // alternate offset 0/1
            payload.extend_from_slice(&1u32.to_be_bytes());
            let tmap = writer.add_exif(outer, &payload);
            writer.add_reference(*b"dimg", tmap, &[outer, map_id]);
            writer.set_primary(outer);
            let mut bytes = writer.finish();
            let at = bytes.windows(4).position(|t| t == b"Exif").unwrap();
            bytes[at..at + 4].copy_from_slice(b"tmap");
            return bytes;
        }
        writer.set_primary(outer);
        writer.finish()
    };

    let options = Options::new().with_max_threads(1);
    let regions = [
        Region::new(0, 0, 17, 13),
        Region::new(239, 0, 17, 13),
        Region::new(0, 115, 17, 13),
        Region::new(239, 115, 17, 13),
        Region::new(118, 56, 20, 16),
    ];

    for (with_alpha, with_tmap) in [(false, false), (true, false), (false, true)] {
        let bytes = build(with_alpha, with_tmap);
        let full = heifer::decode_with_options(&bytes, &options).unwrap();
        let full_8 = heifer::decode_rgba8(&bytes, &options).unwrap();
        let full_srgb = heifer::decode_srgb_with_options(&bytes, &options).unwrap();
        let full_srgb8 = heifer::decode_srgb_rgba8(&bytes, &options).unwrap();
        let full_hdr = heifer::decode_hdr_with_options(&bytes, &options, 4.0).unwrap();

        let mut full_reader = Counted(Cursor::new(&bytes), 0);
        assert_eq!(
            heifer::decode_reader_with_options(&mut full_reader, &options).unwrap(),
            full
        );

        for region in regions {
            let expected = full.crop(region.x, region.y, region.width, region.height);
            let expected_8 = full_8.crop(region.x, region.y, region.width, region.height);
            let expected_srgb = full_srgb.crop(region.x, region.y, region.width, region.height);
            let expected_srgb8 = full_srgb8.crop(region.x, region.y, region.width, region.height);

            assert_eq!(
                heifer::decode_region_with_options(&bytes, region, &options).unwrap(),
                expected
            );
            let mut roi_reader = Counted(Cursor::new(&bytes), 0);
            assert_eq!(
                heifer::decode_reader_region_with_options(&mut roi_reader, region, &options)
                    .unwrap(),
                expected
            );
            if !with_alpha && region.x >= 128 {
                assert!(
                    roi_reader.1 < full_reader.1,
                    "expected partial read on second sub-grid ({} vs {})",
                    roi_reader.1,
                    full_reader.1
                );
            }
            assert_eq!(
                heifer::decode_region_rgba8(&bytes, region, &options).unwrap(),
                expected_8
            );
            assert_eq!(
                heifer::decode_reader_region_rgba8(Cursor::new(&bytes), region, &options).unwrap(),
                expected_8
            );
            assert_eq!(
                heifer::decode_region_srgb_with_options(&bytes, region, &options).unwrap(),
                expected_srgb
            );
            assert_eq!(
                heifer::decode_reader_region_srgb_with_options(
                    Cursor::new(&bytes),
                    region,
                    &options
                )
                .unwrap(),
                expected_srgb
            );
            assert_eq!(
                heifer::decode_region_srgb_rgba8(&bytes, region, &options).unwrap(),
                expected_srgb8
            );
            assert_eq!(
                heifer::decode_reader_region_srgb_rgba8(Cursor::new(&bytes), region, &options)
                    .unwrap(),
                expected_srgb8
            );
            let hdr_slice =
                heifer::decode_hdr_region_with_options(&bytes, region, &options, 4.0).unwrap();
            let hdr_reader = heifer::decode_hdr_reader_region_with_options(
                Cursor::new(&bytes),
                region,
                &options,
                4.0,
            )
            .unwrap();
            assert_eq!(hdr_slice, hdr_reader);
            assert_eq!(
                (hdr_slice.width, hdr_slice.height),
                (region.width, region.height)
            );
            if !with_tmap {
                let mut cropped_hdr =
                    Vec::with_capacity((region.width * region.height * 3) as usize);
                for y in region.y..region.y + region.height {
                    let row = (y as usize * full_hdr.width as usize + region.x as usize) * 3;
                    cropped_hdr
                        .extend_from_slice(&full_hdr.data[row..row + region.width as usize * 3]);
                }
                assert_eq!(hdr_slice.data, cropped_hdr);
            }
        }
    }
}

/// Limited-range monochrome alpha planes must expand identically under single images, grids,
/// nested grids, `iden` wrappers, premultiplied grids, regions and previews.
#[test]
fn limited_range_alpha_matches_across_all_layouts() {
    use heifer_hevc_enc::encoder::{ChromaFormat, CodingOptions, encode_picture_with};

    let limited_alpha = |at: (u32, u32), size: (u32, u32)| -> Picture {
        let y: Vec<u8> = (0..size.0 * size.1)
            .map(|i| {
                let (x, y) = (at.0 + i % size.0, at.1 + i / size.0);
                if x < 8 {
                    16
                } else if x >= W - 8 {
                    235
                } else {
                    (57 + ((x + y) % 161)) as u8
                }
            })
            .collect();
        let coding = CodingOptions::new(ChromaFormat::Monochrome, true);
        let config = EncoderConfig::default().with_full_range(false);
        let picture = encode_picture_with(
            size.0,
            size.1,
            Planes {
                y: &y,
                chroma: None,
            },
            &coding,
            &config,
        )
        .unwrap();
        Picture {
            picture,
            plane: true,
        }
    };
    let alpha_tiles = |writer: &mut HeifWriter| -> Vec<ItemId> {
        [(0, 0), (TILE.0, 0), (0, TILE.1), TILE]
            .into_iter()
            .map(|at| {
                let tile = limited_alpha(at, TILE);
                let mut spec = tile.spec();
                spec.auxiliary_type = None;
                spec.hidden = true;
                writer.add_image(&spec)
            })
            .collect()
    };

    let whole = picture((0, 0), (W, H), false, luma);
    let single_alpha = limited_alpha((0, 0), (W, H));

    // 1. Single image + limited-range monochrome alpha.
    let single_file = {
        let mut writer = HeifWriter::new();
        let img = writer.add_image(&whole.spec());
        writer.add_alpha(img, &single_alpha.spec());
        writer.set_primary(img);
        writer.finish()
    };
    // 2. Grid image + single limited-range monochrome alpha.
    let grid_single_alpha = {
        let mut writer = HeifWriter::new();
        let c_tiles = add_tiles(&mut writer, &tiles(false));
        let grid = writer.add_grid(2, 2, W, H, &c_tiles, None, None);
        writer.add_alpha(grid, &single_alpha.spec());
        writer.set_primary(grid);
        writer.finish()
    };
    // 3. Grid image + grid limited-range monochrome alpha.
    let grid_grid_alpha = {
        let mut writer = HeifWriter::new();
        let c_tiles = add_tiles(&mut writer, &tiles(false));
        let a_tiles = alpha_tiles(&mut writer);
        let grid = writer.add_grid(2, 2, W, H, &c_tiles, None, None);
        let a_grid = writer.add_grid(2, 2, W, H, &a_tiles, None, Some(ALPHA_URN));
        writer.add_reference(*b"auxl", a_grid, &[grid]);
        writer.set_primary(grid);
        writer.finish()
    };
    // 4. `iden` primary wrapping a grid with a limited-range monochrome alpha grid.
    let grid_iden_alpha = {
        let mut writer = HeifWriter::new();
        let c_tiles = add_tiles(&mut writer, &tiles(false));
        let grid = writer.add_grid(2, 2, W, H, &c_tiles, None, None);
        let a_tiles = alpha_tiles(&mut writer);
        let a_grid = writer.add_grid(2, 2, W, H, &a_tiles, None, Some(ALPHA_URN));
        let iden = writer.add_exif(grid, &[]);
        writer.add_reference(*b"dimg", iden, &[grid]);
        writer.add_reference(*b"auxl", a_grid, &[grid]);
        writer.set_primary(iden);
        let mut bytes = writer.finish();
        let at = bytes.windows(4).position(|t| t == b"Exif").unwrap();
        bytes[at..at + 4].copy_from_slice(b"iden");
        bytes
    };
    // 5. Premultiplied grid + limited-range monochrome alpha.
    let prem_grid = {
        let mut writer = HeifWriter::new();
        let c_tiles = add_tiles(&mut writer, &tiles(false));
        let a_tiles = alpha_tiles(&mut writer);
        let grid = writer.add_grid(2, 2, W, H, &c_tiles, None, None);
        let a_grid = writer.add_grid(2, 2, W, H, &a_tiles, None, Some(ALPHA_URN));
        writer.add_reference(*b"auxl", a_grid, &[grid]);
        writer.add_reference(*b"prem", grid, &[a_grid]);
        writer.set_primary(grid);
        writer.finish()
    };

    let expected_alpha: Vec<u8> = heifer::decode_rgba8(&single_file, &Options::new())
        .unwrap()
        .data
        .chunks_exact(4)
        .map(|p| p[3])
        .collect();
    assert_eq!(expected_alpha.iter().copied().min(), Some(0));
    assert_eq!(expected_alpha.iter().copied().max(), Some(255));

    for (name, bytes) in [
        ("single", &single_file),
        ("grid+single_alpha", &grid_single_alpha),
        ("grid+grid_alpha", &grid_grid_alpha),
        ("iden(grid+grid_alpha)", &grid_iden_alpha),
    ] {
        for threads in [1, 4] {
            let options = Options::new().with_max_threads(threads);
            let img8 = heifer::decode_rgba8(bytes, &options).unwrap();
            let got_alpha: Vec<u8> = img8.data.chunks_exact(4).map(|p| p[3]).collect();
            assert_eq!(got_alpha, expected_alpha, "{name} ({threads}T)");
            let region = Region::new(0, 0, W, H);
            let roi = heifer::decode_region_rgba8(bytes, region, &options).unwrap();
            assert_eq!(
                roi.data.chunks_exact(4).map(|p| p[3]).collect::<Vec<_>>(),
                expected_alpha,
                "{name} region ({threads}T)"
            );
            let roi_rdr =
                heifer::decode_reader_region_rgba8(Cursor::new(bytes), region, &options).unwrap();
            assert_eq!(roi_rdr.data, roi.data, "{name} reader region ({threads}T)");
            let preview_opts = PreviewOptions::new(W, H)
                .with_decode_options(options)
                .with_to_srgb(false);
            let preview = heifer::decode_preview_rgba8(bytes, &preview_opts).unwrap();
            assert_eq!(
                preview
                    .data
                    .chunks_exact(4)
                    .map(|p| p[3])
                    .collect::<Vec<_>>(),
                expected_alpha,
                "{name} preview ({threads}T)"
            );
        }
    }

    let prem = heifer::decode_rgba8(&prem_grid, &Options::new()).unwrap();
    for px in prem.data.chunks_exact(4) {
        if px[3] == 0 {
            assert_eq!(
                &px[..3],
                &[0, 0, 0],
                "transparent edge must unpremultiply to 0"
            );
        }
    }
    let prem_alpha: Vec<u8> = prem.data.chunks_exact(4).map(|p| p[3]).collect();
    assert_eq!(prem_alpha, expected_alpha);
}

/// When only one tile of a grid carries an alpha plane, `decode_region` reports `has_alpha`
/// for the whole image (matching `read_info`, `decode` and `Image::crop`).
#[test]
fn partial_tile_alpha_keeps_image_has_alpha_on_opaque_regions() {
    let mut writer = HeifWriter::new();
    let c_tiles = add_tiles(&mut writer, &tiles(false));
    let a_tile = picture((0, 0), TILE, true, alpha);
    writer.add_alpha(c_tiles[0], &a_tile.spec());
    let grid = writer.add_grid(2, 2, W, H, &c_tiles, None, None);
    writer.set_primary(grid);
    let bytes = writer.finish();

    let options = Options::new();
    let full = heifer::decode_rgba8(&bytes, &options).unwrap();
    assert!(full.has_alpha);
    for region in [
        Region::new(TILE.0 + 4, TILE.1 + 4, 20, 16),
        Region::new(W + 10, H + 10, 10, 10),
    ] {
        let expected = full.crop(region.x, region.y, region.width, region.height);
        assert!(expected.has_alpha);
        let roi = heifer::decode_region_rgba8(&bytes, region, &options).unwrap();
        let roi_rdr =
            heifer::decode_reader_region_rgba8(Cursor::new(&bytes), region, &options).unwrap();
        assert_eq!(roi, expected);
        assert_eq!(roi_rdr, expected);
    }
}

/// The image, a region and a preview of a file that repeats a picture too often.
fn refused(bytes: &[u8]) {
    let options = Options::new().with_max_pixels(1 << 20).with_max_threads(1);
    let preview = PreviewOptions::new(16, 16).with_decode_options(options);
    let too_often = |result: Result<Image<u8>, Error>| {
        assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
    };
    too_often(heifer::decode_rgba8(bytes, &options));
    too_often(heifer::decode_region_rgba8(
        bytes,
        Region::new(0, 0, 1, 1),
        &options,
    ));
    too_often(heifer::decode_preview_rgba8(bytes, &preview));
}

#[test]
fn parts_of_a_grid_have_the_limits_of_the_whole() {
    let small = picture((0, 0), (64, 64), false, opaque);
    let mut spec = small.spec();
    (spec.width, spec.height, spec.hidden) = (1, 1, true);
    // A tile made of 256 x 256 pictures.
    let mut writer = HeifWriter::new();
    let one = writer.add_image(&spec);
    let nested = writer.add_hidden_grid(16, 16, 16, 16, &[one; 256], None);
    let nested = writer.add_hidden_grid(16, 16, 256, 256, &[nested; 256], None);
    let grid = writer.add_grid(1, 1, 256, 256, &[nested], None, None);
    writer.set_primary(grid);
    refused(&writer.finish());

    // The same as the alpha plane of plain tiles, one column short, so that it is decoded whole.
    let mut writer = HeifWriter::new();
    let tile = writer.add_image(&small.spec());
    let grid = writer.add_grid(4, 5, 257, 256, &[tile; 20], None, None);
    spec.auxiliary_type = Some(ALPHA_URN);
    let one = writer.add_image(&spec);
    let nested = writer.add_hidden_grid(16, 16, 16, 16, &[one; 256], None);
    let nested = writer.add_hidden_grid(16, 16, 256, 256, &[nested; 256], None);
    let alpha = writer.add_grid(1, 1, 257, 256, &[nested], None, Some(ALPHA_URN));
    writer.add_reference(*b"auxl", alpha, &[grid]);
    writer.set_primary(grid);
    refused(&writer.finish());
}

#[test]
fn a_view_of_one_tile_repeated() {
    let tile = picture((0, 0), (512, 512), false, opaque);
    let mut writer = HeifWriter::new();
    let id = writer.add_image(&tile.spec());
    let side = 512 * 64;
    let grid = writer.add_grid(64, 64, side, side, &[id; 64 * 64], None, None);
    writer.set_primary(grid);
    let mut viewer = heifer::Viewer::open(writer.finish()).unwrap();
    let mut view = |region| viewer.view(region, (64, 64), &heifer::DecodeControl::new());
    let whole = view(Region::new(0, 0, side, side));
    assert!(matches!(whole, Err(Error::Invalid(_))), "{whole:?}");
    view(Region::new(side / 2, side / 2, 600, 600)).unwrap();
}
