//! Files with a `mini` box (brand `mif3`) read like those with a `meta` box.
#![cfg(all(feature = "heic", feature = "heic-encoder", feature = "metadata"))]

use heifer::{EncodeOptions, FileKind, FileTypeResult, Image, Options, Region};
use heifer_isobmff::HeifFile;
use std::io::Cursor;

/// The content of the `n`-th `hvcC` box of a file.
fn config(file: &[u8], n: usize) -> &[u8] {
    let at = file.windows(4).enumerate().filter(|(_, w)| w == b"hvcC");
    let at = at.map(|(i, _)| i).nth(n).unwrap();
    let size = u32::from_be_bytes(file[at - 4..at].try_into().unwrap()) as usize;
    &file[at + 4..at - 4 + size]
}

/// A 4:2:0 image of `width`×`height` with alpha: its file, and the same with a `mini` box.
fn files(width: u32, height: u32) -> (Vec<u8>, Vec<u8>) {
    let mut image = Image::filled(width, height, 8, [255; 4]);
    for (i, px) in (0..).zip(image.data.chunks_exact_mut(4)) {
        let (x, y) = (i % width, i / width);
        px.copy_from_slice(&[x as u16 * 2, y as u16 * 2, 90, 255 - (x + y) as u16]);
    }
    image.has_alpha = true;
    let options = EncodeOptions::new().with_nclx(1, 13, 6);
    let meta = heifer::encode(&image, &options).unwrap();
    let file = HeifFile::parse(&meta).unwrap();
    let alpha_id = file.auxiliary_items(file.primary_id)[0];
    let data = [file.primary_id, alpha_id].map(|id| file.item_data(id).unwrap());
    let configs = [config(&meta, 0), config(&meta, 1)];
    let xmp = b"<x:xmpmeta/>";
    let exif = b"II*\0\x08\0\0\0\0\0\0\0\0\0";

    // Value and number of bits of each field.
    let fields = [
        (0b0000_1100_0110_1000, 16), // full range, alpha, EXIF, XMP, 4:2:0
        (0, 1),                      // small dimensions
        (width as usize - 1, 7),
        (height as usize - 1, 7),
        (0, 3),     // chroma position, 8 bits
        (0, 1),     // straight alpha
        (0b011, 3), // small metadata, large configurations and data
        (configs[0].len(), 12),
        (data[0].len() - 1, 28),
        (data[1].len(), 28),
        (configs[1].len(), 12),
        (0, 1), // metadata not compressed
        (exif.len() - 1, 10),
        (xmp.len() - 1, 10),
    ];
    let mut bits: String = fields.iter().map(|(v, n)| format!("{v:0n$b}")).collect();
    bits.extend(std::iter::repeat_n(
        '0',
        bits.len().next_multiple_of(8) - bits.len(),
    ));
    let byte = |b: &[u8]| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 2).unwrap();
    let mut content: Vec<u8> = bits.as_bytes().chunks(8).map(byte).collect();
    for chunk in [configs[0], configs[1], &data[1], &data[0], exif, xmp] {
        content.extend_from_slice(chunk);
    }
    let mut mini = b"\0\0\0\x10ftypmif3heic\0\0\0\x09free\0".to_vec();
    mini.extend((content.len() as u32 + 8).to_be_bytes());
    mini.extend_from_slice(b"mini");
    mini.append(&mut content);
    (meta, mini)
}

#[test]
fn every_entry_point_reads_mini() {
    let (meta, mini) = files(100, 70);
    let expected = heifer::decode(&meta).unwrap();
    assert!(expected.has_alpha);
    assert_eq!(heifer::decode(&mini).unwrap(), expected);
    assert_eq!(heifer::decode_reader(Cursor::new(&mini)).unwrap(), expected);
    let options = Options::new();
    assert_eq!(
        heifer::decode_rgba8(&mini, &options).unwrap(),
        heifer::decode_rgba8(&meta, &options).unwrap()
    );
    assert_eq!(
        heifer::decode_reader_region(Cursor::new(&mini), Region::new(9, 8, 30, 20)).unwrap(),
        expected.crop(9, 8, 30, 20)
    );
    let small = heifer::PreviewOptions::new(32, 32);
    assert_eq!(
        heifer::decode_preview_rgba8(&mini, &small).unwrap(),
        heifer::decode_preview_rgba8(&meta, &small).unwrap()
    );

    let info = heifer::read_info(&mini).unwrap();
    assert_eq!((info.width, info.height, info.bit_depth), (100, 70, 8));
    assert_eq!((info.kind, info.has_alpha), (FileKind::Heic, true));
    assert_eq!(heifer::read_info_reader(Cursor::new(&mini)).unwrap(), info);
    for metadata in [
        heifer::read_metadata(&mini).unwrap(),
        heifer::read_metadata_reader(Cursor::new(&mini)).unwrap(),
    ] {
        assert!(metadata.exif.unwrap().starts_with(b"II*\0"));
        assert_eq!(metadata.xmp.unwrap(), b"<x:xmpmeta/>");
    }

    assert_eq!(heifer::check_file_type(&mini), FileTypeResult::Supported);
    assert_eq!(heifer::check_file_type(&mini[..12]), FileTypeResult::MayBe);

    // A box that goes on to the end of the file.
    let mut open = mini.clone();
    open[25..29].fill(0);
    assert_eq!(heifer::decode(&open).unwrap(), expected);
    assert_eq!(heifer::decode_reader(Cursor::new(&open)).unwrap(), expected);
    // Lossless edits need a `meta` box.
    let edit = heifer::MetadataPatch::default().with_xmp(heifer::MetadataAction::Remove);
    assert!(heifer::remux_metadata(&mini, &edit).is_err());
}

#[cfg(feature = "image")]
#[test]
fn the_image_crate_detects_mini() {
    heifer::image_crate::register_image_decoder_hooks();
    let (_, mini) = files(100, 70);
    let image = image::load_from_memory(&mini).unwrap();
    assert_eq!((image.width(), image.height()), (100, 70));
}
