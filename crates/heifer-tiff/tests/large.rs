//! Regions, files written and read piece by piece, tiles, BigTIFF, and JPEG and fax encoding.

use std::io::{Cursor, ErrorKind, Read, Seek, SeekFrom, Write};

use heifer_tiff::{
    ByteOrder, Compression, Decoder, EncodeOptions, Encoder, Error, Metadata, Options, Region,
    SampleData, Samples, decode, decode_page_with_options, decode_samples, encode_samples,
    read_info,
};

const LOSSLESS: [Compression; 4] = [
    Compression::None,
    Compression::PackBits,
    Compression::Lzw,
    Compression::Deflate,
];

fn picture(width: u32, height: u32, channels: u16) -> Samples {
    let at = |index: u32| {
        let pixel = index / u32::from(channels);
        let (x, y) = (pixel % width, pixel / width);
        (x * 3 + y * 2 + index % u32::from(channels) * 40 + (x ^ y) % 5) as u8
    };
    let count = width * height * u32::from(channels);
    let data = SampleData::U8((0..count).map(at).collect());
    Samples::new(width, height, channels, data)
}

fn black_and_white(width: u32, height: u32) -> Samples {
    let at = |index: u32| {
        let (x, y) = (index % width, index / width);
        // Text-like shapes, a long run and a row like the one above.
        let ink = (x / 3 + y / 2) % 7 < 2 && y % 11 != 5 || y % 13 == 4;
        if ink { 0 } else { 255 }
    };
    let data = SampleData::U8((0..width * height).map(at).collect());
    Samples::new(width, height, 1, data)
}

fn values(samples: &Samples) -> &[u8] {
    match &samples.data {
        SampleData::U8(values) => values,
        other => panic!("not 8 bits: {other:?}"),
    }
}

fn crop(samples: &Samples, region: Region) -> Samples {
    let channels = usize::from(samples.channels);
    let (left, right) = (region.x as usize, (region.x + region.width) as usize);
    let data = values(samples)
        .chunks_exact(samples.width as usize * channels)
        .skip(region.y as usize)
        .take(region.height as usize)
        .flat_map(|row| &row[left * channels..right * channels])
        .copied()
        .collect();
    Samples {
        width: region.width,
        height: region.height,
        data: SampleData::U8(data),
        ..samples.clone()
    }
}

/// Writes an image with an [`Encoder`], `rows` rows at a time.
fn stream(image: &Samples, rows: u32, options: &EncodeOptions) -> Vec<u8> {
    let mut encoder = Encoder::new(Cursor::new(Vec::new()), options);
    let metadata = &options.metadata;
    encoder.start_page(image.height, metadata).unwrap();
    for y in (0..image.height).step_by(rows as usize) {
        let region = Region {
            x: 0,
            y,
            width: image.width,
            height: rows.min(image.height - y),
        };
        encoder.write_rows(&crop(image, region)).unwrap();
    }
    encoder.finish().unwrap().into_inner()
}

#[test]
fn regions_are_parts_of_the_page() {
    let regions = [
        (0, 0, 75, 50),
        (0, 0, 1, 1),
        (74, 49, 1, 1),
        (13, 7, 33, 29),
        (16, 16, 32, 16),
    ];
    let regions = regions.map(|(x, y, width, height)| Region {
        x,
        y,
        width,
        height,
    });
    let mut options = EncodeOptions::default();
    for channels in [1, 3, 5] {
        let image = picture(75, 50, channels);
        for compression in LOSSLESS {
            for tile_size in [None, Some((16, 32))] {
                options.compression = compression;
                options.tile_size = tile_size;
                options.rows_per_strip = 7;
                let file = encode_samples(&image, &options).unwrap();
                let decoder = Decoder::new(Cursor::new(&file)).unwrap();
                assert_eq!(decoder.chunk_size(), tile_size.unwrap_or((75, 7)));
                let whole = decode(&file).unwrap();
                for region in regions {
                    let part = decoder.decode_samples(region).unwrap();
                    assert_eq!(part, crop(&image, region), "{compression:?} {region:?}");
                    let colours = decoder.decode::<u16>(region).unwrap();
                    let start = (region.y * 75 + region.x) as usize * 4;
                    let row = region.width as usize * 4;
                    assert_eq!(colours.data[..row], whole.data[start..start + row]);
                }
            }
        }
    }

    // Samples that do not start on a byte.
    options.compression = Compression::Group4;
    options.tile_size = None;
    let image = black_and_white(75, 50);
    let file = encode_samples(&image, &options).unwrap();
    let decoder = Decoder::new(Cursor::new(&file)).unwrap();
    for region in regions {
        let part = decoder.decode_samples(region).unwrap();
        assert_eq!(part, crop(&image, region), "{region:?}");
    }
}

#[test]
fn regions_outside_the_page_are_errors() {
    let file = encode_samples(&picture(20, 10, 3), &EncodeOptions::default()).unwrap();
    let decoder = Decoder::new(Cursor::new(&file)).unwrap();
    for (x, y, width, height) in [
        (0, 0, 0, 1),
        (0, 0, 1, 0),
        (20, 0, 1, 1),
        (0, 10, 1, 1),
        (1, 0, 20, 1),
        (1, 1, u32::MAX, u32::MAX),
        (u32::MAX, 0, 1, 1),
    ] {
        let region = Region {
            x,
            y,
            width,
            height,
        };
        assert_eq!(decoder.decode_samples(region), Err(Error::InvalidRegion));
    }
}

#[test]
fn limits_are_those_of_a_region() {
    let image = picture(100, 100, 3);
    let mut options = EncodeOptions::default();
    options.tile_size = Some((16, 16));
    let file = encode_samples(&image, &options).unwrap();
    let limits = Options {
        max_pixels: 1000,
        ..Options::default()
    };
    let whole = decode_page_with_options::<u16>(&file, 0, &limits);
    assert_eq!(whole, Err(Error::Limits));
    let decoder = Decoder::with_options(Cursor::new(&file), &limits).unwrap();
    let mut region = Region {
        x: 40,
        y: 40,
        width: 25,
        height: 40,
    };
    assert_eq!(
        decoder.decode_samples(region).unwrap(),
        crop(&image, region)
    );
    region.height += 1;
    assert_eq!(decoder.decode_samples(region), Err(Error::Limits));
}

#[test]
fn limits_are_those_of_the_strips_a_region_needs() {
    let mut options = EncodeOptions::default();
    options.rows_per_strip = 1000;
    let image = picture(1000, 1000, 1);
    let file = encode_samples(&image, &options).unwrap();
    let region = Region {
        x: 500,
        y: 900,
        width: 100,
        height: 50,
    };
    let decode = |max_alloc| {
        let limits = Options {
            max_alloc,
            ..Options::default()
        };
        let decoder = Decoder::with_options(Cursor::new(&file), &limits).unwrap();
        decoder.decode_samples(region)
    };
    // The strip and its compressed data, not the whole page as RGBA.
    let needed = 2_100_000 + file.len() as u64;
    assert_eq!(decode(needed).unwrap(), crop(&image, region));
    assert_eq!(decode(file.len() as u64), Err(Error::Limits));
    assert_eq!(decode(2_000_000), Err(Error::Limits));
}

#[test]
fn files_have_thousands_of_pages() {
    let options = EncodeOptions::default();
    let mut encoder = Encoder::new(Cursor::new(Vec::new()), &options);
    for page in 0..3000u16 {
        encoder.start_page(1, &Metadata::default()).unwrap();
        let value = SampleData::U16(vec![page]);
        encoder.write_rows(&Samples::new(1, 1, 1, value)).unwrap();
    }
    let file = encoder.finish().unwrap().into_inner();
    let mut decoder = Decoder::new(Cursor::new(&file)).unwrap();
    assert_eq!(decoder.info().page_count, 3000);
    let region = Region {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    for page in [2999, 0, 1500] {
        decoder.set_page(page.into()).unwrap();
        let samples = decoder.decode_samples(region).unwrap();
        assert_eq!(samples.data, SampleData::U16(vec![page]));
    }
}

#[test]
fn a_file_is_the_same_piece_by_piece() {
    let mut options = EncodeOptions::default();
    // Strips of an odd size.
    options.compression = Compression::None;
    options.rows_per_strip = 3;
    let image = picture(5, 11, 1);
    let file = encode_samples(&image, &options).unwrap();
    assert!(stream(&image, 4, &options) == file);
    for (compression, image) in LOSSLESS
        .map(|compression| (compression, picture(90, 61, 3)))
        .into_iter()
        .chain([
            (Compression::Jpeg, picture(90, 61, 3)),
            (Compression::Jpeg, picture(90, 61, 1)),
            (Compression::CcittRle, black_and_white(90, 61)),
            (Compression::Group3, black_and_white(90, 61)),
            (Compression::Group4, black_and_white(90, 61)),
        ])
    {
        for tile_size in [None, Some((32, 16))] {
            for big_tiff in [false, true] {
                options.compression = compression;
                options.tile_size = tile_size;
                options.big_tiff = big_tiff;
                options.rows_per_strip = 16;
                let file = encode_samples(&image, &options).unwrap();
                assert_eq!(file[2], if big_tiff { 43 } else { 42 });
                assert_eq!(read_info(&file).unwrap().compression, compression);
                for rows in [1, 7, 16, 40, 61] {
                    let same = stream(&image, rows, &options) == file;
                    assert!(same, "{compression:?} {tile_size:?} {rows}");
                }
                if compression != Compression::Jpeg {
                    assert_eq!(decode_samples(&file).unwrap(), image, "{compression:?}");
                }
            }
        }
    }
}

#[test]
fn pages_have_their_own_size_and_metadata() {
    let (first, second) = (picture(30, 20, 3), picture(7, 40, 1));
    for (byte_order, big_tiff) in [(ByteOrder::Little, true), (ByteOrder::Big, false)] {
        let mut options = EncodeOptions::default();
        options.byte_order = byte_order;
        options.big_tiff = big_tiff;
        let mut encoder = Encoder::new(Cursor::new(Vec::new()), &options);
        for (page, name) in [(&first, "first"), (&second, "second")] {
            let mut metadata = Metadata::default();
            metadata.description = Some(name.into());
            encoder.start_page(page.height, &metadata).unwrap();
            encoder.write_rows(page).unwrap();
        }
        let file = encoder.finish().unwrap().into_inner();
        let mut decoder = Decoder::new(Cursor::new(&file)).unwrap();
        for (index, page, name) in [(1, &second, "second"), (0, &first, "first")] {
            decoder.set_page(index).unwrap();
            let info = decoder.info();
            assert_eq!((info.width, info.height), (page.width, page.height));
            assert_eq!(info.page_count, 2);
            let region = Region {
                x: 0,
                y: 0,
                width: page.width,
                height: page.height,
            };
            assert_eq!(&decoder.decode_samples(region).unwrap(), page);
            let metadata = decoder.metadata().unwrap();
            assert_eq!(metadata.description.as_deref(), Some(name));
        }
        assert!(decoder.set_page(2).is_err());
        assert_eq!(decoder.info().width, 30, "the page is still the last one");
    }
}

#[test]
fn rows_that_do_not_fit_are_errors() {
    let options = EncodeOptions::default();
    let none = Metadata::default();
    let new = || Encoder::new(Cursor::new(Vec::new()), &options);
    let invalid = |result| assert!(matches!(result, Err(Error::InvalidImage(_))), "{result:?}");

    invalid(new().finish().map(drop));
    invalid(new().write_rows(&picture(4, 1, 3)));

    let mut encoder = new();
    encoder.start_page(5, &none).unwrap();
    encoder.write_rows(&picture(4, 3, 3)).unwrap();
    invalid(encoder.write_rows(&picture(5, 1, 3)));
    invalid(encoder.write_rows(&picture(4, 1, 1)));
    invalid(encoder.write_rows(&picture(4, 3, 3)));
    // None of these took the place of the right rows.
    encoder.write_rows(&picture(4, 2, 3)).unwrap();
    let file = encoder.finish().unwrap().into_inner();
    let mut expected = values(&picture(4, 3, 3)).to_vec();
    expected.extend(values(&picture(4, 2, 3)));
    assert_eq!(values(&decode_samples(&file).unwrap()), expected);

    let mut encoder = new();
    encoder.start_page(5, &none).unwrap();
    encoder.write_rows(&picture(4, 3, 3)).unwrap();
    invalid(encoder.finish().map(drop));
}

/// A file on a disk that fills up, then has room again.
struct Disk {
    file: Cursor<Vec<u8>>,
    fails: bool,
}

impl Write for Disk {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.fails {
            self.fails = false;
            return Err(ErrorKind::StorageFull.into());
        }
        self.file.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Seek for Disk {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(to)
    }
}

impl Read for Disk {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(ErrorKind::TimedOut.into())
    }
}

#[test]
fn errors_of_readers_and_writers_are_given() {
    let disk = || Disk {
        file: Cursor::new(vec![0; 100]),
        fails: true,
    };
    let mut encoder = Encoder::new(disk(), &EncodeOptions::default());
    encoder.start_page(4, &Metadata::default()).unwrap();
    let rows = picture(4, 4, 3);
    let full = Err(Error::Io(ErrorKind::StorageFull));
    assert_eq!(encoder.write_rows(&rows), full);
    // Trying again would leave a hole.
    assert!(encoder.write_rows(&rows).is_err());
    for _ in 0..2 {
        assert!(encoder.start_page(4, &Metadata::default()).is_err());
    }
    assert!(encoder.finish().is_err());

    let error = Decoder::new(disk()).map(drop);
    assert_eq!(error, Err(Error::Io(ErrorKind::TimedOut)));
}

#[test]
fn jpeg_is_close_to_the_image() {
    let mut options = EncodeOptions::default();
    options.compression = Compression::Jpeg;
    for (width, height) in [(1, 1), (17, 9), (100, 75)] {
        for channels in [1, 3] {
            // Smooth, as photos are.
            let mut image = picture(width, height, channels);
            if let SampleData::U8(data) = &mut image.data {
                for (index, value) in (0..).zip(data) {
                    let pixel = index / u32::from(channels);
                    *value = (pixel % width + pixel / width) as u8 + 20;
                }
            }
            let mut last = usize::MAX;
            for (quality, allowed) in [(100, 2), (75, 6), (30, 16)] {
                options.jpeg_quality = quality;
                for tile_size in [None, Some((64, 32))] {
                    options.tile_size = tile_size;
                    let file = encode_samples(&image, &options).unwrap();
                    let decoded = decode_samples(&file).unwrap();
                    assert_eq!(decoded.channels, channels);
                    let pairs = values(&decoded).iter().zip(values(&image));
                    let worst = pairs.map(|(a, b)| a.abs_diff(*b)).max().unwrap();
                    assert!(worst <= allowed, "{width}x{height} {quality}: {worst}");
                    if tile_size.is_none() {
                        assert!(file.len() <= last);
                        last = file.len();
                    }
                }
            }
        }
    }
}

#[test]
fn lossy_and_fax_data_need_the_right_samples() {
    let mut options = EncodeOptions::default();
    let mut alpha = picture(8, 8, 4);
    alpha.alpha = Some(3);
    let deep = Samples::new(8, 8, 1, SampleData::U16(vec![0; 64]));
    let mut signed = deep.clone();
    signed.data = SampleData::I8(vec![0; 64]);
    let refused = |image: &Samples, options: &EncodeOptions| {
        let result = encode_samples(image, options);
        assert!(matches!(result, Err(Error::InvalidImage(_))), "{result:?}");
    };
    options.compression = Compression::Jpeg;
    for image in [&alpha, &picture(8, 8, 2), &deep, &signed] {
        refused(image, &options);
    }
    for compression in [
        Compression::CcittRle,
        Compression::Group3,
        Compression::Group4,
    ] {
        options.compression = compression;
        for image in [&alpha, &picture(8, 8, 3), &deep, &signed] {
            refused(image, &options);
        }
        // Gray would be lost.
        let mut gray = black_and_white(8, 8);
        if let SampleData::U8(data) = &mut gray.data {
            data[63] = 254;
        }
        refused(&gray, &options);
    }
    options.compression = Compression::Lzw;
    for tile_size in [(0, 16), (16, 0), (16, 24), (100, 16)] {
        options.tile_size = Some(tile_size);
        refused(&picture(8, 8, 3), &options);
    }
}

#[test]
fn fax_codes_have_every_run_length() {
    let mut options = EncodeOptions::default();
    // Runs of 0 to 2623 pixels of both colours, then longer ones.
    let width = 6000;
    let lengths = (0..2624).chain([2624, 3000, 5119, 5120, 5999, 6000]);
    let mut data = Vec::new();
    for (row, length) in lengths.enumerate() {
        let (ink, paper) = if row % 2 == 0 { (0, 255) } else { (255, 0) };
        data.extend((0..width).map(|x| if x < length { ink } else { paper }));
    }
    let height = data.len() as u32 / width as u32;
    let image = Samples::new(width as u32, height, 1, SampleData::U8(data));
    for compression in [
        Compression::CcittRle,
        Compression::Group3,
        Compression::Group4,
    ] {
        options.compression = compression;
        let file = encode_samples(&image, &options).unwrap();
        assert!(
            decode_samples(&file).unwrap() == image,
            "{compression:?} differs"
        );
    }
}

#[test]
fn damaged_files_are_the_same_error_from_a_reader() {
    let mut options = EncodeOptions::default();
    options.tile_size = Some((16, 16));
    options.big_tiff = true;
    let image = picture(40, 40, 3);
    let region = Region {
        x: 0,
        y: 0,
        width: 40,
        height: 40,
    };
    for compression in [Compression::Deflate, Compression::Jpeg] {
        options.compression = compression;
        let file = encode_samples(&image, &options).unwrap();
        for at in 0..file.len() {
            for change in [0xFF, 0x01] {
                let mut damaged = file.clone();
                damaged[at] ^= change;
                // Like `read_info`, a decoder counts the pages: their links have to be right.
                let Ok(info) = read_info(&damaged) else {
                    continue;
                };
                if (info.width, info.height) == (40, 40) {
                    let decoder = Decoder::new(Cursor::new(&damaged)).unwrap();
                    let same = decoder.decode_samples(region) == decode_samples(&damaged);
                    assert!(same, "{compression:?}, byte {at}");
                }
            }
        }
        for length in 0..file.len() {
            assert!(Decoder::new(Cursor::new(&file[..length])).is_err());
        }
    }
}
