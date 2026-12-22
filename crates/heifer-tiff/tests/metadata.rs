//! Metadata: colour profile, XMP, EXIF, GPS, orientation, resolution and texts.

use heifer_tiff::{
    ByteOrder, EncodeOptions, Error, Image, Metadata, Orientation, Resolution, ResolutionUnit,
    encode, encode_pages, read_info, read_metadata, read_page_metadata,
};

const ORDERS: [ByteOrder; 2] = [ByteOrder::Little, ByteOrder::Big];

fn image() -> Image<u8> {
    Image::new(3, 2, 8, false, vec![200; 24])
}

fn write(metadata: &Metadata, byte_order: ByteOrder) -> Result<Vec<u8>, Error> {
    let mut options = EncodeOptions::default();
    options.byte_order = byte_order;
    options.metadata = metadata.clone();
    let file = encode(&image(), &options)?;
    // A BigTIFF file keeps the same ones.
    options.big_tiff = true;
    let big = encode(&image(), &options)?;
    assert_eq!(read_metadata(&big), read_metadata(&file));
    Ok(file)
}

/// A tag, and its values as numbers of the size of its type.
type Tag = (u16, u16, Vec<u64>);

fn size(field_type: u16) -> usize {
    match field_type {
        3 => 2,
        4 | 5 => 4,
        12 => 8,
        _ => 1,
    }
}

fn number(value: u64, size: usize, order: ByteOrder) -> Vec<u8> {
    match order {
        ByteOrder::Big => value.to_be_bytes()[8 - size..].to_vec(),
        _ => value.to_le_bytes()[..size].to_vec(),
    }
}

/// Appends a directory, and gives its offset.
fn directory(out: &mut Vec<u8>, tags: &[Tag], order: ByteOrder) -> u64 {
    let mut entries = Vec::new();
    for (tag, field_type, values) in tags {
        let size = size(*field_type);
        let mut bytes: Vec<u8> = values
            .iter()
            .flat_map(|&value| number(value, size, order))
            .collect();
        let count = values.len() / if *field_type == 5 { 2 } else { 1 };
        if bytes.len() > 4 {
            let offset = out.len() as u64;
            out.extend(bytes);
            bytes = number(offset, 4, order);
        }
        bytes.resize(4, 0);
        entries.extend(number(u64::from(*tag), 2, order));
        entries.extend(number(u64::from(*field_type), 2, order));
        entries.extend(number(count as u64, 4, order));
        entries.extend(bytes);
    }
    let offset = out.len() as u64;
    out.extend(number(tags.len() as u64, 2, order));
    out.extend(entries);
    out.extend([0; 4]);
    offset
}

fn text(value: &str) -> Vec<u64> {
    value.bytes().chain([0]).map(u64::from).collect()
}

/// EXIF data as a camera writes them, with tags that are not about the picture.
fn exif(order: ByteOrder) -> Vec<u8> {
    let mut out = match order {
        ByteOrder::Big => b"MM\0*\0\0\0\0".to_vec(),
        _ => b"II*\0\0\0\0\0".to_vec(),
    };
    let interoperability = directory(&mut out, &[(1, 2, text("R98"))], order);
    let exif = [
        (33434, 5, vec![1, 250]),
        (34855, 3, vec![640]),
        (
            36864,
            7,
            vec![b'0'.into(), b'2'.into(), b'3'.into(), b'2'.into()],
        ),
        (37500, 7, (0..40).collect()),
        (40965, 4, vec![interoperability]),
    ];
    let exif = directory(&mut out, &exif, order);
    let gps = [
        (0, 1, vec![2, 3, 0, 0]),
        (1, 2, text("N")),
        (2, 5, vec![46, 1, 12, 1, 1234, 100]),
    ];
    let gps = directory(&mut out, &gps, order);
    let page = [
        (256, 4, vec![4000]),
        (271, 2, text("Heif")),
        (272, 2, text("Phone 1")),
        (274, 3, vec![6]),
        (282, 5, vec![72, 1]),
        (283, 5, vec![72, 1]),
        (296, 3, vec![2]),
        (305, 2, text("1.0")),
        (33550, 12, vec![1.5f64.to_bits(), 2.5f64.to_bits()]),
        (34665, 4, vec![exif]),
        (34853, 4, vec![gps]),
        // An offset, which would mean nothing in another file.
        (330, 4, vec![123]),
    ];
    let page = directory(&mut out, &page, order);
    out[4..8].copy_from_slice(&number(page, 4, order));
    out
}

#[test]
fn every_field_round_trips() {
    let mut nothing = Metadata::default();
    nothing.orientation = Some(Orientation::TopLeft);
    for order in ORDERS {
        let file = write(&Metadata::default(), order).unwrap();
        assert_eq!(read_metadata(&file).unwrap(), nothing);

        let mut metadata = Metadata::default();
        // Values of up to 4 bytes are inside their tag.
        metadata.icc = Some(vec![1, 2, 3]);
        metadata.xmp = Some(b"<x:xmpmeta/>".to_vec());
        metadata.orientation = Some(Orientation::LeftBottom);
        metadata.resolution = Some(Resolution {
            x: (30_000, 254),
            y: (118, 1),
            unit: ResolutionUnit::Centimeter,
        });
        metadata.description = Some("Été à Genève".into());
        metadata.make = Some("H".into());
        metadata.model = Some(String::new());
        metadata.software = Some("heifer".into());
        metadata.date_time = Some("2026:12:22 15:30:00".into());
        metadata.artist = Some("A; B".into());
        metadata.copyright = Some("photographer\0editor".into());
        let file = write(&metadata, order).unwrap();
        let mut read = read_metadata(&file).unwrap();
        assert!(read.exif.take().is_some());
        assert_eq!(read, metadata);
        assert_eq!(
            read_info(&file).unwrap().orientation,
            Orientation::LeftBottom
        );
    }
}

#[test]
fn exif_keeps_everything_about_the_picture() {
    for from in ORDERS {
        let mut metadata = Metadata::default();
        metadata.exif = Some(exif(from));
        for to in ORDERS {
            let file = write(&metadata, to).unwrap();
            let read = read_metadata(&file).unwrap();
            assert_eq!(read.make.as_deref(), Some("Heif"));
            assert_eq!(read.model.as_deref(), Some("Phone 1"));
            assert_eq!(read.software.as_deref(), Some("1.0"));
            assert_eq!(read.orientation, Some(Orientation::RightTop));
            assert_eq!(read.resolution, Some(Resolution::from_dpi(72)));
            // The bytes of the values, in the order of the file.
            let has = |bytes: &[u8]| {
                let exif = read.exif.as_ref().unwrap();
                exif.windows(bytes.len()).any(|window| window == bytes)
            };
            let numbers = |values: &[u64], size| -> Vec<u8> {
                values
                    .iter()
                    .flat_map(|&value| number(value, size, to))
                    .collect()
            };
            assert!(has(&numbers(&[46, 1, 12, 1, 1234, 100], 4)), "GPS");
            assert!(has(&numbers(&[1, 250], 4)), "exposure");
            assert!(
                has(&numbers(&[1.5f64.to_bits(), 2.5f64.to_bits()], 8)),
                "GeoTIFF"
            );
            assert!(has(b"R98"), "interoperability");
            assert!(has(&(0..40).collect::<Vec<u8>>()), "maker note");
            // The width and the foreign offset stay out.
            assert!(!has(&numbers(&[4000], 4)));
            assert!(!has(&numbers(&[123], 4)));

            // Another round changes nothing.
            let again = write(&read, to).unwrap();
            assert_eq!(again, file);
            assert_eq!(read_metadata(&again).unwrap(), read);
        }
    }
}

#[test]
fn fields_replace_those_of_the_exif_data() {
    let mut metadata = Metadata::default();
    // As in JPEG files.
    metadata.exif = Some([b"Exif\0\0", exif(ByteOrder::Big).as_slice()].concat());
    metadata.orientation = Some(Orientation::TopLeft);
    metadata.resolution = Some(Resolution::from_dpi(300));
    metadata.make = Some("Other".into());
    let read = read_metadata(&write(&metadata, ByteOrder::Little).unwrap()).unwrap();
    assert_eq!(read.orientation, Some(Orientation::TopLeft));
    assert_eq!(read.resolution.unwrap().dpi(), Some((300.0, 300.0)));
    assert_eq!(read.make.as_deref(), Some("Other"));
    assert_eq!(read.model.as_deref(), Some("Phone 1"));
}

#[test]
fn texts_that_are_not_utf_8_are_latin_1_and_keep_their_bytes() {
    let mut metadata = Metadata::default();
    metadata.artist = Some("Ren_".into());
    let mut file = write(&metadata, ByteOrder::Little).unwrap();
    let at = file
        .windows(5)
        .position(|bytes| bytes == b"Ren_\0")
        .unwrap();
    file[at + 3] = 0xE9;
    let read = read_metadata(&file).unwrap();
    assert_eq!(read.artist.as_deref(), Some("René"));
    let again = write(&read, ByteOrder::Big).unwrap();
    assert!(again.windows(5).any(|bytes| bytes == b"Ren\xE9\0"));
}

#[test]
fn pages_have_their_metadata() {
    let mut options = EncodeOptions::default();
    options.metadata.artist = Some("Someone".into());
    let file = encode_pages(&[image(), image()], &options).unwrap();
    for page in 0..2 {
        let read = read_page_metadata(&file, page).unwrap();
        assert_eq!(read.artist.as_deref(), Some("Someone"));
    }
    assert!(read_page_metadata(&file, 2).is_err());
}

#[test]
fn damaged_exif_data_are_an_error_or_left_out() {
    let mut metadata = Metadata::default();
    for bytes in [&b""[..], b"II*\0", b"not EXIF data"] {
        metadata.exif = Some(bytes.to_vec());
        assert!(matches!(
            write(&metadata, ByteOrder::Little),
            Err(Error::InvalidImage(_))
        ));
    }
    let good = exif(ByteOrder::Little);
    for at in 0..good.len() {
        for value in [0, 1, 0x7F, 0xFF] {
            let mut bad = good.clone();
            bad[at] = value;
            metadata.exif = Some(bad);
            if let Ok(file) = write(&metadata, ByteOrder::Big) {
                read_metadata(&file).unwrap();
            }
        }
        metadata.exif = Some(good[..at].to_vec());
        let _ = write(&metadata, ByteOrder::Little);
    }
}
