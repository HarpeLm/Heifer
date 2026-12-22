//! TIFF decoding of arbitrary bytes and encoding of arbitrary small images: must never panic,
//! every API must agree on the file, and every encoded file must decode back to its pixels.
#![no_main]
use std::io::Cursor;

use heifer_tiff::{
    ByteOrder, Compression, Decoder, EncodeOptions, Encoder, Image, Options, Orientation, Region,
    SampleData, Samples, decode_all_with_options, decode_page_with_options,
    decode_rgba8_with_options, decode_samples_with_options, decode_with_options, encode,
    encode_pages, encode_samples, page_count, read_info_with_options, read_metadata,
};
use libfuzzer_sys::fuzz_target;

/// Small budgets keep a 64 KB input from claiming gigabytes.
const OPTIONS: Options = Options {
    max_pixels: 1 << 14,
    max_alloc: 4 * 1024 * 1024,
    max_threads: 1,
};

fn expected8(image: &Image<u8>) -> Image {
    let data = image
        .data
        .chunks_exact(4)
        .flat_map(|pixel| {
            [
                pixel[0].into(),
                pixel[1].into(),
                pixel[2].into(),
                if image.has_alpha {
                    pixel[3].into()
                } else {
                    255
                },
            ]
        })
        .collect();
    Image::new(image.width, image.height, 8, image.has_alpha, data)
}

fn expected16(image: &Image) -> Image {
    if image.has_alpha {
        return image.clone();
    }
    let mut data = image.data.clone();
    for pixel in data.chunks_exact_mut(4) {
        pixel[3] = if image.bit_depth == 8 { 255 } else { 65535 };
    }
    Image::new(image.width, image.height, image.bit_depth, false, data)
}

fn decode_case(data: &[u8]) {
    let info = read_info_with_options(data, &OPTIONS);
    let count = page_count(data);
    let image = decode_with_options(data, &OPTIONS);
    let rgba = decode_rgba8_with_options(data, &OPTIONS);
    let first = decode_page_with_options::<u16>(data, 0, &OPTIONS);
    assert_eq!(first, image, "page 0 differs from decode");
    assert_eq!(
        rgba.is_ok(),
        image.is_ok(),
        "8-bit and 16-bit decodes disagree"
    );
    let samples = decode_samples_with_options(data, &OPTIONS);
    assert_eq!(samples.is_ok(), image.is_ok(), "samples and RGBA disagree");
    let threaded = Options {
        max_threads: 2,
        ..OPTIONS
    };
    if let Ok(image) = &image {
        let other = decode_with_options(data, &threaded).as_ref() == Ok(image);
        assert!(other, "the pixels depend on the threads");
    }
    decode_region(data, image.as_ref().ok());
    if let Ok(metadata) = read_metadata(data) {
        // Written once, the metadata no longer change.
        let mut options = EncodeOptions::default();
        options.metadata = metadata;
        let pixel = Image::new(1, 1, 8, false, vec![0u8; 4]);
        let file = encode(&pixel, &options).expect("metadata that were read can be written");
        options.metadata = read_metadata(&file).expect("metadata that were written can be read");
        assert_eq!(encode(&pixel, &options), Ok(file), "the metadata changed");
    }
    if let (Ok(rgba), Ok(image)) = (&rgba, &image) {
        assert_eq!(rgba.data, image.to_rgba8(), "8-bit conversion differs");
        assert_eq!(rgba.bit_depth, 8);
    }
    if let (Ok(info), Ok(count)) = (&info, &count) {
        assert_eq!(info.page_count, *count, "page count differs from read_info");
    }
    if let (Ok(info), Ok(image)) = (&info, &image) {
        assert_eq!((info.width, info.height), (image.width, image.height));
        assert_eq!(info.bit_depth, image.bit_depth);
        assert_eq!(info.has_alpha, image.has_alpha);
    }
    if let Ok(images) = decode_all_with_options(data, &OPTIONS) {
        if let Ok(count) = count {
            assert_eq!(images.len(), count, "decoded page count differs");
        }
        for (index, expected) in images.iter().enumerate() {
            let page = decode_page_with_options::<u16>(data, index, &OPTIONS).expect("decodable page");
            assert_eq!(&page, expected, "page {index} differs from decode_all");
        }
    }
}

/// A part of the page has the pixels of the whole one.
fn decode_region(data: &[u8], whole: Option<&Image>) {
    let Ok(decoder) = Decoder::with_options(Cursor::new(data), &OPTIONS) else {
        return;
    };
    let (width, height) = (decoder.info().width, decoder.info().height);
    let at = |index: usize| data.get(index).copied().map_or(0, u32::from);
    let end = data.len().saturating_sub(2);
    let (x, y) = (at(end) % width, at(end + 1) % height);
    let region = Region {
        x,
        y,
        width: (width - x).min(at(end / 2) + 1),
        height: (height - y).min(at(end / 2 + 1) + 1),
    };
    let part = decoder.decode::<u16>(region);
    let samples = decoder.decode_samples(region);
    assert_eq!(part.is_ok(), samples.is_ok(), "samples and RGBA disagree");
    let Some(whole) = whole else {
        return;
    };
    let part = part.expect("a part of a page that decodes");
    let rows = whole.data.chunks_exact(width as usize * 4).skip(y as usize);
    for (row, part) in rows.zip(part.data.chunks_exact(region.width as usize * 4)) {
        assert_eq!(&row[x as usize * 4..][..part.len()], part, "{region:?}");
    }
}

fn encode_case(data: &[u8]) {
    let [w, h, flags, rows, extra, samples @ ..] = data else {
        return;
    };
    if samples.is_empty() {
        return;
    }
    let width = u32::from(w % 17) + 1;
    let height = u32::from(h % 17) + 1;
    let depth = if flags & 1 == 0 { 8 } else { 16 };
    let has_alpha = flags & 2 != 0;
    let compression = match (flags >> 2) & 3 {
        0 => Compression::None,
        1 => Compression::Lzw,
        2 => Compression::Deflate,
        _ => Compression::PackBits,
    };
    let mut options = EncodeOptions::default();
    options.compression = compression;
    options.byte_order = if flags & 16 == 0 {
        ByteOrder::Little
    } else {
        ByteOrder::Big
    };
    options.predictor = flags & 32 != 0;
    options.rows_per_strip = match rows % 4 {
        0 => 0,
        1 => 1,
        2 => u32::from(rows >> 2) + 1,
        _ => height + 3,
    };
    let sample = |i: usize| samples[i % samples.len()];
    let count = width as usize * height as usize * 4;
    let pages = if extra & 1 != 0 { 2 } else { 1 };
    if depth == 8 {
        let image = |seed: usize| {
            let pixels: Vec<u8> = (0..count).map(|i| sample(seed + i)).collect();
            Image::new(width, height, 8, has_alpha, pixels)
        };
        let first = image(0);
        let encoded = encode(&first, &options).expect("valid image must encode");
        let decoded = decode_with_options(&encoded, &OPTIONS).expect("encoded file must decode");
        assert_eq!(decoded, expected8(&first), "8-bit round trip differs");
        let rgba = decode_rgba8_with_options(&encoded, &OPTIONS).expect("encoded file decodes");
        assert_eq!(rgba.data, decoded.to_rgba8(), "8-bit conversion differs");
        if pages == 2 {
            let second = image(1);
            let bytes = encode_pages(&[first.clone(), second.clone()], &options)
                .expect("valid images must encode");
            let all = decode_all_with_options(&bytes, &OPTIONS).expect("encoded file decodes");
            assert_eq!(all, vec![expected8(&first), expected8(&second)]);
            assert_eq!(page_count(&bytes), Ok(2));
            let second_page = decode_page_with_options::<u16>(&bytes, 1, &OPTIONS).expect("page 1");
            assert_eq!(second_page, expected8(&second));
        }
    } else {
        let image = |seed: usize| {
            let pixels: Vec<u16> = (0..count)
                .map(|i| {
                    let low = u16::from(sample(seed + 2 * i));
                    let high = u16::from(sample(seed + 2 * i + 1));
                    (high << 8) | low
                })
                .collect();
            Image::new(width, height, 16, has_alpha, pixels)
        };
        let first = image(0);
        let encoded = encode(&first, &options).expect("valid image must encode");
        let decoded = decode_with_options(&encoded, &OPTIONS).expect("encoded file must decode");
        assert_eq!(decoded, expected16(&first), "16-bit round trip differs");
        let rgba = decode_rgba8_with_options(&encoded, &OPTIONS).expect("encoded file decodes");
        assert_eq!(rgba.data, decoded.to_rgba8(), "16-bit conversion differs");
        if pages == 2 {
            let second = image(1);
            let bytes = encode_pages(&[first.clone(), second.clone()], &options)
                .expect("valid images must encode");
            let all = decode_all_with_options(&bytes, &OPTIONS).expect("encoded file decodes");
            assert_eq!(all, vec![expected16(&first), expected16(&second)]);
            assert_eq!(page_count(&bytes), Ok(2));
            let second_page = decode_page_with_options::<u16>(&bytes, 1, &OPTIONS).expect("page 1");
            assert_eq!(second_page, expected16(&second));
        }
    }
}

/// Samples of every type, with 1 to 6 channels, in every compression, with metadata.
fn samples_case(data: &[u8]) {
    let [w, h, flags, format, pixels @ ..] = data else {
        return;
    };
    let (width, height) = (u32::from(w % 40) + 1, u32::from(h % 40) + 1);
    let channels = u16::from(format >> 4) % 6 + 1;
    let count = (width * height * u32::from(channels)) as usize;
    let byte = |index: usize| *pixels.get(index % pixels.len().max(1)).unwrap_or(&0);
    let wide = |i: usize| u64::from_le_bytes(std::array::from_fn(|at| byte(8 * i + at)));
    let values = (0..count).map(wide);
    // Without NaN, which differs from itself.
    let float = |value: u64| (value as i64 >> 32) as f64 / 4096.0;
    let data = match format % 10 {
        0 => SampleData::U8((0..count).map(byte).collect()),
        1 => SampleData::U16(values.map(|value| value as u16).collect()),
        2 => SampleData::U32(values.map(|value| value as u32).collect()),
        3 => SampleData::U64(values.collect()),
        4 => SampleData::I8(values.map(|value| value as i8).collect()),
        5 => SampleData::I16(values.map(|value| value as i16).collect()),
        6 => SampleData::I32(values.map(|value| value as i32).collect()),
        7 => SampleData::I64(values.map(|value| value as i64).collect()),
        8 => SampleData::F32(values.map(|value| float(value) as f32).collect()),
        _ => SampleData::F64(values.map(float).collect()),
    };
    let image = Samples::new(width, height, channels, data);
    let mut options = EncodeOptions::default();
    options.compression = [
        Compression::None,
        Compression::PackBits,
        Compression::Lzw,
        Compression::Deflate,
    ][usize::from(flags >> 4 & 3)];
    options.predictor = flags & 64 == 0;
    options.byte_order = if flags & 128 == 0 {
        ByteOrder::Little
    } else {
        ByteOrder::Big
    };
    options.max_threads = 1;
    options.metadata.icc = Some(pixels.to_vec());
    options.metadata.orientation = Some(Orientation::RightTop);
    let shape = pixels.first().copied().unwrap_or(0);
    options.big_tiff = shape & 1 != 0;
    if shape & 2 != 0 {
        let size = |bits: u8| (u32::from(bits & 3) + 1) * 16;
        options.tile_size = Some((size(shape >> 2), size(shape >> 4)));
    }
    options.rows_per_strip = u32::from(shape >> 6) * 9;
    lossy_case(&image, &options);
    let encoded = encode_samples(&image, &options).expect("valid samples must encode");
    assert!(
        stream(&image, u32::from(shape) % 23 + 1, &options) == encoded,
        "streamed file differs"
    );
    let decoded = decode_samples_with_options(&encoded, &OPTIONS).expect("encoded file decodes");
    assert_eq!(decoded, image, "samples differ after a round trip");
    let mut metadata = read_metadata(&encoded).expect("encoded file has metadata");
    metadata.exif = None;
    assert_eq!(metadata, options.metadata);
}

/// Writes 8-bit samples a few rows at a time.
fn stream(image: &Samples, rows: u32, options: &EncodeOptions) -> Vec<u8> {
    let mut encoder = Encoder::new(Cursor::new(Vec::new()), options);
    encoder
        .start_page(image.height, &options.metadata)
        .expect("a page can start");
    let SampleData::U8(data) = &image.data else {
        encoder.write_rows(image).expect("valid rows");
        return encoder.finish().expect("all rows are there").into_inner();
    };
    let row = image.width as usize * usize::from(image.channels);
    for part in data.chunks(row * rows as usize) {
        let part = Samples {
            height: (part.len() / row) as u32,
            data: SampleData::U8(part.to_vec()),
            ..image.clone()
        };
        encoder.write_rows(&part).expect("valid rows");
    }
    encoder.finish().expect("all rows are there").into_inner()
}

/// JPEG and fax data: only some samples fit, and JPEG changes them.
fn lossy_case(image: &Samples, options: &EncodeOptions) {
    let SampleData::U8(data) = &image.data else {
        return;
    };
    let mut options = options.clone();
    options.compression = Compression::Jpeg;
    options.jpeg_quality = data[data.len() / 2];
    if let Ok(encoded) = encode_samples(image, &options) {
        let decoded = decode_samples_with_options(&encoded, &OPTIONS).expect("JPEG file decodes");
        assert_eq!((decoded.width, decoded.height), (image.width, image.height));
        assert!(
            stream(image, 5, &options) == encoded,
            "streamed JPEG differs"
        );
    }
    if image.channels != 1 {
        return;
    }
    let mut image = image.clone();
    // Runs rather than noise.
    let ink = |&value: &u8| if value < 128 { 0 } else { 255 };
    image.data = SampleData::U8(data.iter().map(ink).collect());
    for compression in [
        Compression::CcittRle,
        Compression::Group3,
        Compression::Group4,
    ] {
        options.compression = compression;
        let encoded = encode_samples(&image, &options).expect("black and white samples encode");
        let decoded = decode_samples_with_options(&encoded, &OPTIONS).expect("fax file decodes");
        assert_eq!(decoded, image, "{compression:?} differs after a round trip");
    }
}

fuzz_target!(|data: &[u8]| {
    decode_case(data);
    encode_case(data);
    samples_case(data);
});
