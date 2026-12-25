//! What the command keeps of the metadata and of the gain map of HEIC files, through the binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use heifer::{EncodeOptions, Exif, Image};
use heifer_isobmff::{MetadataAction, MetadataUpdate};
use image::{ImageDecoder, ImageReader};

/// A new folder for one test.
fn folder(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn heifer(dir: &Path, args: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_heifer"));
    command.current_dir(dir).args(args.split(' '));
    command.output().unwrap()
}

/// Runs the command, which must succeed, and gives its error messages.
fn run(dir: &Path, args: &str) -> String {
    let output = heifer(dir, args);
    let errors = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{args}: {errors}");
    errors
}

/// EXIF data with an orientation of 6 and a manufacturer, at the end of the data.
fn exif() -> Vec<u8> {
    let mut exif = b"II*\0\x08\0\0\0\x02\0".to_vec();
    exif.extend(b"\x0F\x01\x02\0\x06\0\0\0\x26\0\0\0");
    exif.extend(b"\x12\x01\x03\0\x01\0\0\0\x06\0\0\0");
    exif.extend(b"\0\0\0\0Maker\0");
    exif
}

/// A small HEIC file whose EXIF item is `item`, as stored.
fn heic(item: &[u8]) -> Vec<u8> {
    let image = Image::filled(64, 48, 8, [200, 100, 50, 255]);
    let bytes = heifer::encode(&image, &EncodeOptions::default()).unwrap();
    let update = MetadataUpdate::new().with_exif(MetadataAction::Replace(item));
    heifer_isobmff::remux_metadata(&bytes, &update).unwrap()
}

/// The EXIF data of an output.
fn exif_of(path: &Path) -> Option<Vec<u8>> {
    let reader = ImageReader::open(path).unwrap();
    let mut decoder = reader.into_decoder().unwrap();
    decoder.exif_metadata().unwrap()
}

#[test]
fn upright_pixels_never_come_with_an_orientation() {
    let dir = folder("heic-orientation");
    std::fs::write(dir.join("in.heic"), heic(&[&[0; 4], &exif()[..]].concat())).unwrap();
    for options in [
        "",
        " --color-space srgb",
        " --color-space display-p3",
        " --tone-map soft",
        " --tone-map aces --color-space display-p3",
    ] {
        run(&dir, &format!("in.heic out.png --force{options}"));
        let exif = exif_of(&dir.join("out.png")).unwrap();
        let exif = Exif::parse(&exif).unwrap();
        assert_eq!(exif.orientation(), Some(1), "{options}");
        assert_eq!(exif.make(), Some("Maker"), "{options}");
    }
}

#[test]
fn exif_data_with_padding_fits_in_a_jpeg() {
    let dir = folder("heic-exif-padding");
    let convert = |item: &[u8]| {
        std::fs::write(dir.join("in.heic"), heic(item)).unwrap();
        let errors = run(&dir, "in.heic out.jpg --force");
        (exif_of(&dir.join("out.jpg")), errors)
    };

    // Xiaomi: an APP1 segment, then other data.
    let tiff = exif();
    let mut item = vec![0, 0, 0, 10, 0xFF, 0xE1, 0, 8 + tiff.len() as u8];
    item.extend(b"Exif\0\0");
    item.extend(&tiff);
    item.resize(100_000, 0xAA);
    let (exif, errors) = convert(&item);
    assert_eq!(exif.unwrap().len(), tiff.len());
    assert_eq!(errors, "");

    // Sony: data that no tag refers to.
    let mut item = [&[0; 4], &tiff[..]].concat();
    item.resize(100_000, 0xAA);
    let (exif, errors) = convert(&item);
    let exif = exif.unwrap();
    assert_eq!(Exif::parse(&exif).unwrap().make(), Some("Maker"));
    assert_eq!(errors, "");

    // A tag that does need them all.
    item[4 + 14..4 + 18].copy_from_slice(&90_000u32.to_le_bytes());
    let (exif, errors) = convert(&item);
    assert_eq!(exif, None);
    assert!(errors.contains("too long for JPEG"), "{errors}");
}

#[test]
fn iso_gain_maps_are_written() {
    let dir = folder("heic-gain-map");
    let base = Image::filled(64, 48, 8, [128, 128, 128, 255]);
    // As bright as the base on the left, brighter on the right.
    let light = |i: usize| if i % 64 < 32 { 0.2158 } else { 0.8632 };
    let data = (0..64 * 48).flat_map(|i| [light(i); 3]).collect();
    let hdr = heifer::HdrImage::new(64, 48, 4.0, data);
    let bytes = heifer::encode_hdr(&base, &hdr, &EncodeOptions::default()).unwrap();
    std::fs::write(dir.join("in.heic"), bytes).unwrap();

    run(&dir, "in.heic out.png --gain-map");
    let map = image::open(dir.join("out.gain-map.png")).unwrap();
    assert_eq!(map.color(), image::ColorType::L16);
    let map = map.into_luma16();
    let (left, right) = (map[(1, 1)].0[0], map[(map.width() - 2, 1)].0[0]);
    assert!(left < 6000 && right > 60000, "{left} {right}");

    // It is not written over without --force, and nothing else is found in a plain file.
    std::fs::remove_file(dir.join("out.png")).unwrap();
    let output = heifer(&dir, "in.heic out.png --gain-map");
    let errors = String::from_utf8(output.stderr).unwrap();
    assert!(
        !output.status.success() && errors.contains("exists"),
        "{errors}"
    );
    std::fs::write(dir.join("plain.heic"), heic(&[])).unwrap();
    let output = heifer(&dir, "plain.heic plain.png --gain-map");
    let errors = String::from_utf8(output.stderr).unwrap();
    assert!(errors.contains("no HDR gain map"), "{errors}");
}
