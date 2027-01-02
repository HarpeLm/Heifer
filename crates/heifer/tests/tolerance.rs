//! Files that break a rule the image does not depend on, as real cameras and tools write them:
//! every way to read them must give the image, and the same one.
#![cfg(all(feature = "heic", feature = "heic-encoder", feature = "metadata"))]

use std::io::Cursor;

use heifer::{EncodeFormat, EncodeOptions, Image, Metadata};
use heifer_isobmff::HeifFile;
use heifer_isobmff::boxes::HevcConfig;
use heifer_isobmff::writer::{HeifWriter, ImageSpec};

/// The image of `file`, or the error, that must be the same for a slice, a reader and `image`.
fn read_everywhere(file: &[u8]) -> Result<Image, String> {
    let slice = heifer::decode(file).map_err(|e| e.to_string());
    let reader = heifer::decode_reader(Cursor::new(file)).map_err(|e| e.to_string());
    assert_eq!(slice.is_ok(), reader.is_ok(), "{slice:?}\n{reader:?}");
    if let (Ok(slice), Ok(reader)) = (&slice, &reader) {
        assert_eq!(slice, reader);
    }
    #[cfg(feature = "image")]
    {
        heifer::image_crate::register_image_decoder_hooks();
        let image = image::load_from_memory(file).map(|image| image.into_rgba8().into_raw());
        assert_eq!(
            image.ok(),
            slice.as_ref().ok().map(Image::to_rgba8),
            "the `image` hook"
        );
    }
    slice
}

fn noise(side: u32) -> Image {
    let mut state = 1u32;
    let mut samples = Vec::new();
    for _ in 0..side * side {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        samples.extend([24, 16, 8].map(|shift| (state >> shift) as u16 & 255));
        samples.push(255);
    }
    Image::new(side, side, 8, false, samples)
}

fn position(file: &[u8], what: &[u8]) -> usize {
    let mut windows = file.windows(what.len());
    windows.position(|w| w == what).expect("in the file")
}

fn replace(file: &mut [u8], from: &[u8], to: &[u8]) {
    let at = position(file, from);
    file[at..at + to.len()].copy_from_slice(to);
}

fn bx(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
    let mut b = ((content.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend_from_slice(kind);
    b.extend_from_slice(content);
    b
}

/// Apple writes the extents of some metadata items with a length of 0, that was read as "to the
/// end of the file": Vision Pro photos were refused by the reader, and gave the image as metadata.
#[test]
fn metadata_extents_of_length_0_are_empty() {
    let image = noise(64);
    let metadata = Metadata::new()
        .with_exif(b"II*\0\x08\0\0\0\0\0\0\0\0\0".to_vec())
        .with_xmp(b"<x/>".to_vec());
    let options = EncodeOptions::new().with_format(EncodeFormat::Lossless);
    let mut file = heifer::encode_with_metadata(&image, &metadata, &options).unwrap();
    let parsed = HeifFile::parse(&file).unwrap();
    let extents = |id| parsed.item(id).unwrap().location.clone().unwrap().extents;
    let first = extents(parsed.primary_id)[0].offset as u32;
    let mut entries = Vec::new();
    for item in &parsed.items {
        if matches!(&item.item_type.0, b"Exif" | b"mime") {
            let extent = extents(item.id)[0];
            entries.push([extent.offset as u32, extent.length as u32].map(u32::to_be_bytes));
        }
    }
    assert_eq!(entries.len(), 2);
    // Before the data of the image, as Apple stores them.
    for entry in entries {
        let empty = [first, 0].map(u32::to_be_bytes);
        replace(&mut file, entry.as_flattened(), empty.as_flattened());
    }

    assert_eq!(read_everywhere(&file).unwrap(), image);
    for read in [
        heifer::read_metadata(&file).unwrap(),
        heifer::read_metadata_reader(Cursor::new(&file)).unwrap(),
    ] {
        assert_eq!((read.exif, read.xmp), (None, None));
    }
    // Copies keep the image, and do not give the items its data either.
    let patch = heifer::MetadataPatch::new().with_iptc(heifer::MetadataAction::Replace(b"\x1c"));
    let copy = heifer::remux_metadata(&file, &patch).unwrap();
    assert_eq!(read_everywhere(&copy).unwrap(), image);
    assert_eq!(heifer::read_metadata(&copy).unwrap().xmp, None);
}

/// Bytes added by a phone, a tool or a web server after the last box.
#[test]
fn junk_after_the_last_box_is_ignored() {
    let file = heifer::encode(&noise(16), &EncodeOptions::new()).unwrap();
    let image = heifer::decode(&file).unwrap();
    let tails: [&[u8]; 6] = [
        b"<br /><b>Warning</b>: an error page",
        &[0xFF; 64],
        b"\xFF\xD8\xFF\xE0\0\x10JFIF\0",
        b"\0\0\0\x04free",
        b"\0\0\x10\0mpvdcut short",
        b"\0\0\0\x01free\0\0",
    ];
    for tail in tails {
        let file = [&file, tail].concat();
        assert_eq!(read_everywhere(&file).unwrap(), image, "{tail:?}");
        assert!(heifer::read_info(&file).is_ok());
        assert!(heifer::read_info_reader(Cursor::new(&file)).is_ok());
        // Without what describes the image, it is still an error.
        let end = position(&file, b"meta") - 4;
        assert!(read_everywhere(&[&file[..end], tail].concat()).is_err());
    }

    let frames = [noise(16), noise(16)];
    let file = heifer::encode_sequence(&frames, &[0.1; 2], &EncodeOptions::new()).unwrap();
    let file = [&file[..], b"<html>"].concat();
    assert_eq!(heifer::decode_sequence(&file).unwrap().count(), 2);
    let frames = heifer::decode_sequence_reader(Cursor::new(&file)).unwrap();
    assert_eq!(frames.count(), 2);
}

/// Two pictures, the first being the primary image, and a property of 9 bytes that cannot be
/// parsed as a `kind` one, on the first or the second.
fn with_malformed_property(kind: &[u8; 4], on_primary: bool) -> Vec<u8> {
    let picture = heifer::encode(&noise(16), &EncodeOptions::new()).unwrap();
    let source = HeifFile::parse(&picture).unwrap();
    let config: &HevcConfig = source.hevc_config(source.primary_id).unwrap().unwrap();
    // The same NAL units, whose lengths the writer adds.
    let data = source.item_data(source.primary_id).unwrap();
    let mut slices = Vec::new();
    let mut rest = &data[..];
    while let Some((length, tail)) = rest.split_first_chunk() {
        let (slice, tail) = tail.split_at(u32::from_be_bytes(*length) as usize);
        slices.push(slice.to_vec());
        rest = tail;
    }
    let mut writer = HeifWriter::new();
    let spec = ImageSpec::new(16, 16, config.clone(), &slices);
    let ids = [writer.add_image(&spec), writer.add_image(&spec)];
    writer.add_icc_profile(ids[usize::from(!on_primary)], &[0xFF; 5]);
    let mut file = writer.finish();
    let at = position(&file, b"colrprof");
    file[at..at + 4].copy_from_slice(kind);
    if kind == b"colr" {
        file[at + 4..at + 8].copy_from_slice(b"nclx");
    }
    file
}

#[test]
fn malformed_properties_only_matter_to_the_items_that_need_them() {
    let image = read_everywhere(&with_malformed_property(b"free", false)).unwrap();
    for kind in [
        b"mdcv", b"pixi", b"hvcC", b"ispe", b"colr", b"clap", b"uncC", b"cmpd",
    ] {
        let name = kind.escape_ascii();
        let file = with_malformed_property(kind, false);
        assert_eq!(read_everywhere(&file).unwrap(), image, "{name}");
        // Pictures decode the same without what only describes them.
        let descriptive = matches!(kind, b"mdcv" | b"pixi");
        let other = HeifFile::parse(&file).unwrap().items[1].id;
        let parsed = HeifFile::parse(&file).unwrap();
        let decoded = heifer::decode_item(&parsed, other, &Default::default());
        assert_eq!(decoded.is_ok(), descriptive, "{name}");
        let primary = read_everywhere(&with_malformed_property(kind, true));
        assert_eq!(primary.is_ok(), descriptive, "{name}");
    }
}

#[test]
fn a_missing_pitm_is_the_first_displayed_image() {
    // A grid, whose tiles come first, with a thumbnail.
    let image = Image::filled(2100, 100, 8, [200, 100, 50, 255]);
    let mut file = heifer::encode(&image, &EncodeOptions::new()).unwrap();
    let expected = heifer::decode(&file).unwrap();
    replace(&mut file, b"pitm", b"free");
    assert_eq!(read_everywhere(&file).unwrap(), expected);
    let info = heifer::read_info(&file).unwrap();
    assert_eq!((info.width, info.height), (2100, 100));
}

#[test]
fn the_handler_only_matters_without_images() {
    let mut file = heifer::encode(&noise(16), &EncodeOptions::new()).unwrap();
    let image = heifer::decode(&file).unwrap();
    replace(&mut file, b"pict", &[0; 4]);
    assert_eq!(read_everywhere(&file).unwrap(), image);
    let at = position(&file, b"infe");
    replace(&mut file[at..], b"hvc1", b"data");
    let error = read_everywhere(&file).unwrap_err();
    assert!(error.contains("`hdlr`"), "{error}");
}

#[test]
fn a_second_meta_box_is_ignored() {
    let file = heifer::encode(&noise(16), &EncodeOptions::new()).unwrap();
    let image = heifer::decode(&file).unwrap();
    for handler in [b"mdta", b"pict"] {
        let mut hdlr = vec![0; 25];
        hdlr[8..12].copy_from_slice(handler);
        let meta = [vec![0; 4], bx(b"hdlr", &hdlr)].concat();
        let file = [file.clone(), bx(b"meta", &meta)].concat();
        assert_eq!(read_everywhere(&file).unwrap(), image);
        let patch = heifer::MetadataPatch::new().with_xmp(heifer::MetadataAction::Replace(b"<x/>"));
        let copy = heifer::remux_metadata(&file, &patch).unwrap();
        assert_eq!(read_everywhere(&copy).unwrap(), image);
        assert_eq!(
            heifer::read_metadata(&copy).unwrap().xmp.as_deref(),
            Some(&b"<x/>"[..])
        );
    }
}
