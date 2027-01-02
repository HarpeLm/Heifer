//! Decoding of uncompressed images (`unci`, ISO/IEC 23001-17) as primary images.
//!
//! The synthetic files exercise every layout the decoder supports. The libheif fixtures at the
//! end are optional: run `scripts/fetch-fixtures.sh` to download them.

use heifer::Error;
use heifer::Image;

/// One component of a synthetic uncompressed frame.
#[derive(Clone, Copy)]
struct Component {
    depth: u8,
    align: u8,
}

const fn c8() -> Component {
    Component { depth: 8, align: 0 }
}

/// Layout of a synthetic uncompressed frame, mirroring the fields of `uncC` and `cmpd`.
struct Layout {
    width: u32,
    height: u32,
    components: Vec<Component>,
    /// `cmpd` component types; empty to omit the `cmpd` box.
    types: Vec<u16>,
    sampling: u8,
    interleave: u8,
    pixel_size: u32,
    row_align_size: u32,
    tile_align_size: u32,
    columns: u32,
    rows: u32,
    block_size: u8,
    little_endian: bool,
    /// Compression type of the `cmpC` box; `None` to omit it.
    compression: Option<[u8; 4]>,
}

impl Layout {
    fn new(width: u32, height: u32, components: &[Component], types: &[u16]) -> Self {
        Self {
            width,
            height,
            components: components.to_vec(),
            types: types.to_vec(),
            sampling: 0,
            interleave: 0,
            pixel_size: 0,
            row_align_size: 0,
            tile_align_size: 0,
            columns: 1,
            rows: 1,
            block_size: 0,
            little_endian: false,
            compression: None,
        }
    }
}

fn bx(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
    let mut b = ((content.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend_from_slice(kind);
    b.extend_from_slice(content);
    b
}

fn full_box(kind: &[u8; 4], version: u8, flags: u32, content: &[u8]) -> Vec<u8> {
    let mut body = ((u32::from(version) << 24) | (flags & 0xFF_FFFF))
        .to_be_bytes()
        .to_vec();
    body.extend_from_slice(content);
    bx(kind, &body)
}

fn ispe(width: u32, height: u32) -> Vec<u8> {
    let mut content = width.to_be_bytes().to_vec();
    content.extend_from_slice(&height.to_be_bytes());
    full_box(b"ispe", 0, 0, &content)
}

fn cmpd(types: &[u16]) -> Vec<u8> {
    let mut content = (types.len() as u32).to_be_bytes().to_vec();
    for &component_type in types {
        content.extend_from_slice(&component_type.to_be_bytes());
    }
    bx(b"cmpd", &content)
}

fn uncc(layout: &Layout) -> Vec<u8> {
    let mut content = Vec::new();
    content.extend_from_slice(&0u32.to_be_bytes()); // profile
    content.extend_from_slice(&(layout.components.len() as u32).to_be_bytes());
    for (index, component) in layout.components.iter().enumerate() {
        content.extend_from_slice(&(index as u16).to_be_bytes());
        content.push(component.depth - 1);
        content.push(0); // unsigned
        content.push(component.align);
    }
    content.push(layout.sampling);
    content.push(layout.interleave);
    content.push(layout.block_size);
    content.push(if layout.little_endian { 0x80 } else { 0 });
    content.extend_from_slice(&layout.pixel_size.to_be_bytes());
    content.extend_from_slice(&layout.row_align_size.to_be_bytes());
    content.extend_from_slice(&layout.tile_align_size.to_be_bytes());
    content.extend_from_slice(&(layout.columns - 1).to_be_bytes());
    content.extend_from_slice(&(layout.rows - 1).to_be_bytes());
    full_box(b"uncC", 0, 0, &content)
}

fn infe(id: u16, item_type: &[u8; 4]) -> Vec<u8> {
    let mut content = id.to_be_bytes().to_vec();
    content.extend_from_slice(&0u16.to_be_bytes()); // item_protection_index
    content.extend_from_slice(item_type);
    content.push(0); // name
    full_box(b"infe", 2, 0, &content)
}

/// A minimal HEIF file whose primary image is one uncompressed item stored in `idat`.
fn uncompressed_file(layout: &Layout, data: &[u8]) -> Vec<u8> {
    let mut iloc = vec![0x44, 0x00];
    iloc.extend_from_slice(&1u16.to_be_bytes());
    iloc.extend_from_slice(&1u16.to_be_bytes());
    iloc.extend_from_slice(&1u16.to_be_bytes()); // construction method 1 (idat)
    iloc.extend_from_slice(&0u16.to_be_bytes()); // data_reference_index
    iloc.extend_from_slice(&1u16.to_be_bytes()); // extent_count
    iloc.extend_from_slice(&0u32.to_be_bytes()); // extent_offset
    iloc.extend_from_slice(&(data.len() as u32).to_be_bytes());

    let mut ipco = ispe(layout.width, layout.height);
    if !layout.types.is_empty() {
        ipco.extend(cmpd(&layout.types));
    }
    ipco.extend(uncc(layout));
    let mut property_count = if layout.types.is_empty() { 2 } else { 3 };
    if let Some(compression) = &layout.compression {
        ipco.extend(full_box(
            b"cmpC",
            0,
            0,
            &[compression, &[0; 4][..]].concat(),
        ));
        property_count += 1;
    }
    let mut ipma = 1u32.to_be_bytes().to_vec();
    ipma.extend_from_slice(&1u16.to_be_bytes());
    ipma.push(property_count);
    for index in 1..=property_count {
        ipma.push(index);
    }

    let mut hdlr = vec![0; 4];
    hdlr.extend_from_slice(b"pict");
    hdlr.extend_from_slice(&[0; 13]);
    let mut iinf = 1u16.to_be_bytes().to_vec();
    iinf.extend(infe(1, b"unci"));
    let mut meta = full_box(b"hdlr", 0, 0, &hdlr);
    meta.extend(full_box(b"pitm", 0, 0, &1u16.to_be_bytes()));
    meta.extend(full_box(b"iloc", 1, 0, &iloc));
    meta.extend(full_box(b"iinf", 0, 0, &iinf));
    meta.extend(bx(
        b"iprp",
        &[bx(b"ipco", &ipco), full_box(b"ipma", 0, 0, &ipma)].concat(),
    ));
    meta.extend(bx(b"idat", data));

    let mut bytes = bx(b"ftyp", b"mif1\0\0\0\0mif1heic");
    bytes.extend(full_box(b"meta", 0, 0, &meta));
    bytes
}

fn rgba(image: &Image, x: u32, y: u32) -> [u16; 4] {
    let i = (y as usize * image.width as usize + x as usize) * 4;
    [
        image.data[i],
        image.data[i + 1],
        image.data[i + 2],
        image.data[i + 3],
    ]
}

#[test]
fn component_interleave_rgb_is_decoded() {
    let layout = Layout::new(2, 2, &[c8(), c8(), c8()], &[4, 5, 6]);
    let data = [
        255, 0, 0, 255, // red
        0, 255, 255, 0, // green
        0, 0, 128, 255, // blue
    ];
    let bytes = uncompressed_file(&layout, &data);
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!((image.width, image.height, image.bit_depth), (2, 2, 8));
    assert!(!image.has_alpha);
    assert_eq!(rgba(&image, 0, 0), [255, 0, 0, 255]);
    assert_eq!(rgba(&image, 1, 0), [0, 255, 0, 255]);
    assert_eq!(rgba(&image, 0, 1), [0, 255, 128, 255]);
    assert_eq!(rgba(&image, 1, 1), [255, 0, 255, 255]);
}

#[test]
fn pixel_interleave_rgba_is_decoded() {
    let mut layout = Layout::new(2, 2, &[c8(), c8(), c8(), c8()], &[4, 5, 6, 7]);
    layout.interleave = 1;
    let data = [
        255, 0, 0, 255, 0, 255, 0, 128, // row 0
        0, 0, 255, 64, 10, 20, 30, 40, // row 1
    ];
    let bytes = uncompressed_file(&layout, &data);
    let image = heifer::decode(&bytes).unwrap();
    assert!(image.has_alpha);
    assert_eq!(rgba(&image, 0, 0), [255, 0, 0, 255]);
    assert_eq!(rgba(&image, 1, 0), [0, 255, 0, 128]);
    assert_eq!(rgba(&image, 0, 1), [0, 0, 255, 64]);
    assert_eq!(rgba(&image, 1, 1), [10, 20, 30, 40]);
}

#[test]
fn row_interleave_skips_alignment_padding() {
    let mut layout = Layout::new(2, 2, &[c8(), c8(), c8()], &[4, 5, 6]);
    layout.interleave = 3;
    layout.row_align_size = 4;
    let data = [
        255, 0, 9, 9, 0, 255, 9, 9, 0, 0, 9, 9, // row 0, R, G, B
        0, 255, 7, 7, 255, 0, 7, 7, 128, 255, 7, 7, // row 1
    ];
    let bytes = uncompressed_file(&layout, &data);
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!(rgba(&image, 0, 0), [255, 0, 0, 255]);
    assert_eq!(rgba(&image, 1, 0), [0, 255, 0, 255]);
    assert_eq!(rgba(&image, 0, 1), [0, 255, 128, 255]);
    assert_eq!(rgba(&image, 1, 1), [255, 0, 255, 255]);
}

#[test]
fn component_interleave_tiles_are_row_major() {
    let mut layout = Layout::new(4, 2, &[c8(), c8(), c8()], &[4, 5, 6]);
    layout.columns = 2;
    let data = [
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, // tile 0: R, G, B
        13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, // tile 1
    ];
    let bytes = uncompressed_file(&layout, &data);
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!(rgba(&image, 0, 0), [1, 5, 9, 255]);
    assert_eq!(rgba(&image, 1, 0), [2, 6, 10, 255]);
    assert_eq!(rgba(&image, 2, 0), [13, 17, 21, 255]);
    assert_eq!(rgba(&image, 3, 1), [16, 20, 24, 255]);
}

#[test]
fn tile_component_interleave_stores_components_first() {
    let mut layout = Layout::new(4, 2, &[c8(), c8(), c8()], &[4, 5, 6]);
    layout.columns = 2;
    layout.interleave = 4;
    let data = [
        1, 2, 3, 4, 13, 14, 15, 16, // R: tile 0, tile 1
        5, 6, 7, 8, 17, 18, 19, 20, // G
        9, 10, 11, 12, 21, 22, 23, 24, // B
    ];
    let bytes = uncompressed_file(&layout, &data);
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!(rgba(&image, 0, 0), [1, 5, 9, 255]);
    assert_eq!(rgba(&image, 2, 0), [13, 17, 21, 255]);
    assert_eq!(rgba(&image, 0, 1), [3, 7, 11, 255]);
    assert_eq!(rgba(&image, 3, 1), [16, 20, 24, 255]);
}

#[test]
fn packed_seven_bit_components_are_decoded() {
    let mut layout = Layout::new(
        1,
        1,
        &[
            Component { depth: 7, align: 0 },
            Component { depth: 7, align: 0 },
            Component { depth: 7, align: 0 },
        ],
        &[4, 5, 6],
    );
    layout.interleave = 1;
    // 1111111 0000001 1000000, padded to three bytes.
    let data = [0xFE, 0x06, 0x00];
    let bytes = uncompressed_file(&layout, &data);
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!(image.bit_depth, 7);
    assert_eq!(rgba(&image, 0, 0), [127, 1, 64, 127]);
}

#[test]
fn byte_aligned_components_are_decoded() {
    let components = [
        Component {
            depth: 12,
            align: 2,
        },
        Component {
            depth: 12,
            align: 2,
        },
        Component {
            depth: 12,
            align: 2,
        },
    ];
    let mut layout = Layout::new(1, 1, &components, &[4, 5, 6]);
    layout.interleave = 1;
    let data = [0x01, 0x23, 0x04, 0x56, 0x07, 0x89];
    let bytes = uncompressed_file(&layout, &data);
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!(image.bit_depth, 12);
    assert_eq!(rgba(&image, 0, 0), [0x123, 0x456, 0x789, 0xFFF]);
}

#[test]
fn sixteen_bit_components_are_decoded() {
    let components = [
        Component {
            depth: 16,
            align: 0,
        },
        Component {
            depth: 16,
            align: 0,
        },
        Component {
            depth: 16,
            align: 0,
        },
    ];
    let layout = Layout::new(1, 1, &components, &[4, 5, 6]);
    let data = [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC];
    let bytes = uncompressed_file(&layout, &data);
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!(image.bit_depth, 16);
    assert_eq!(rgba(&image, 0, 0), [0x1234, 0x5678, 0x9ABC, 0xFFFF]);
}

#[test]
fn ycbcr_420_component_interleave_is_decoded() {
    let mut layout = Layout::new(4, 2, &[c8(), c8(), c8()], &[1, 2, 3]);
    layout.sampling = 2;
    let mut data = vec![128u8; 4 * 2]; // Y
    data.extend_from_slice(&[128, 128]); // Cb
    data.extend_from_slice(&[128, 128]); // Cr
    let bytes = uncompressed_file(&layout, &data);
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!((image.width, image.height, image.bit_depth), (4, 2, 8));
    for y in 0..2 {
        for x in 0..4 {
            assert_eq!(rgba(&image, x, y), [128, 128, 128, 255], "pixel {x},{y}");
        }
    }
}

#[test]
fn ycbcr_420_mixed_interleave_is_decoded() {
    let mut layout = Layout::new(4, 2, &[c8(), c8(), c8()], &[1, 2, 3]);
    layout.sampling = 2;
    layout.interleave = 2;
    let mut data = vec![128u8; 4 * 2]; // Y, two rows
    data.extend_from_slice(&[128, 128, 128, 128]); // Cb, Cr for row 0
    data.extend_from_slice(&[128, 128, 128, 128]); // Cb, Cr for row 1
    let bytes = uncompressed_file(&layout, &data);
    let image = heifer::decode(&bytes).unwrap();
    for y in 0..2 {
        for x in 0..4 {
            assert_eq!(rgba(&image, x, y), [128, 128, 128, 255], "pixel {x},{y}");
        }
    }
}

#[test]
fn eight_bit_wide_decoding_matches() {
    let layout = Layout::new(2, 2, &[c8(), c8(), c8()], &[4, 5, 6]);
    let data = [255, 0, 0, 255, 0, 255, 255, 0, 0, 0, 128, 255];
    let bytes = uncompressed_file(&layout, &data);
    let wide = heifer::decode(&bytes).unwrap();
    let narrow = heifer::decode_rgba8(&bytes, &heifer::Options::default()).unwrap();
    assert_eq!(narrow.bit_depth, 8);
    assert_eq!(wide.width, narrow.width);
    for (a, b) in wide.data.iter().zip(&narrow.data) {
        assert_eq!(*a as u8, *b);
    }
}

#[test]
fn blocks_and_little_endian_decode_and_unsupported_layouts_are_refused() {
    let mut layout = Layout::new(2, 2, &[c8(), c8(), c8()], &[4, 5, 6]);
    layout.block_size = 1;
    let img = heifer::decode(&uncompressed_file(&layout, &[0; 12])).unwrap();
    assert_eq!((img.width, img.height), (2, 2));

    let mut layout = Layout::new(2, 2, &[c8(), c8(), c8()], &[4, 5, 6]);
    layout.little_endian = true;
    let img = heifer::decode(&uncompressed_file(&layout, &[0; 12])).unwrap();
    assert_eq!((img.width, img.height), (2, 2));

    let mut layout = Layout::new(2, 2, &[c8()], &[0]);
    layout.interleave = 5;
    let error = heifer::decode(&uncompressed_file(&layout, &[0; 4])).unwrap_err();
    assert!(
        matches!(&error, Error::Unsupported(m) if m.contains("multi-Y")),
        "{error}"
    );
}

fn fixture(name: &str) -> Option<Vec<u8>> {
    let path = format!(
        "{}/../../tests/fixtures/real/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(_) => {
            eprintln!("skipping: {path} not found (run scripts/fetch-fixtures.sh)");
            None
        }
    }
}

#[test]
fn libheif_rgb_fixtures_match_across_interleave_modes() {
    const FILES: [&str; 5] = [
        "libheif__uncompressed_comp_RGB.heif",
        "libheif__uncompressed_comp_RGB_tiled.heif",
        "libheif__uncompressed_pix_RGB_tiled.heif",
        "libheif__uncompressed_row_RGB_tiled.heif",
        "libheif__uncompressed_tile_RGB_tiled.heif",
    ];
    for name in FILES {
        let Some(bytes) = fixture(name) else {
            return;
        };
        let image = heifer::decode(&bytes).unwrap();
        assert_eq!(
            (image.width, image.height, image.bit_depth),
            (30, 20, 8),
            "{name}"
        );
        assert!(!image.has_alpha, "{name}");
        assert_eq!(rgba(&image, 0, 0), [255, 0, 0, 255], "{name}");
        assert_eq!(rgba(&image, 4, 0), [0, 128, 0, 255], "{name}");
        assert_eq!(rgba(&image, 8, 0), [0, 0, 255, 255], "{name}");
        assert_eq!(rgba(&image, 28, 0), [128, 128, 128, 255], "{name}");
        assert_eq!(rgba(&image, 8, 4), [255, 255, 255, 255], "{name}");
        assert_eq!(rgba(&image, 8, 8), [0, 0, 0, 255], "{name}");
    }
}

#[test]
fn libheif_alpha_fixture_is_decoded() {
    let Some(bytes) = fixture("libheif__uncompressed_comp_ABGR.heif") else {
        return;
    };
    let image = heifer::decode(&bytes).unwrap();
    assert!(image.has_alpha);
    assert_eq!(rgba(&image, 0, 0), [255, 0, 0, 255]);
    assert_eq!(rgba(&image, 4, 4), [0, 0, 255, 204]);
}

#[test]
fn libheif_mono_fixture_is_decoded() {
    let Some(bytes) = fixture("libheif__uncompressed_comp_M.heif") else {
        return;
    };
    let image = heifer::decode(&bytes).unwrap();
    assert!(!image.has_alpha);
    assert_eq!(rgba(&image, 0, 0), [255, 255, 255, 255]);
    assert_eq!(rgba(&image, 4, 0), [0, 0, 0, 255]);
    assert_eq!(rgba(&image, 8, 4), [255, 255, 255, 255]);
}

#[test]
fn libheif_sixteen_bit_fixture_is_decoded() {
    let Some(bytes) = fixture("libheif__uncompressed_comp_B16R16G16.heif") else {
        return;
    };
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!(image.bit_depth, 16);
    assert_eq!(rgba(&image, 0, 0), [65535, 0, 0, 65535]);
    assert_eq!(rgba(&image, 4, 0), [0, 32896, 0, 65535]);
}

#[test]
fn libheif_ycbcr_fixture_is_decoded() {
    let Some(bytes) = fixture("libheif__uncompressed_comp_YUV_420.heif") else {
        return;
    };
    let image = heifer::decode(&bytes).unwrap();
    assert_eq!((image.width, image.height), (32, 20));
    let red = rgba(&image, 0, 0);
    assert!(red[0] > 240 && red[1] < 10 && red[2] < 10, "{red:?}");
    let blue = rgba(&image, 8, 0);
    assert!(blue[0] < 10 && blue[1] < 10 && blue[2] > 240, "{blue:?}");
}

/// Found by review: the planes were allocated from `ispe` before the data length was checked,
/// so a few bytes could ask for gigabytes.
#[test]
fn data_shorter_than_the_declared_size_is_rejected_first() {
    let layout = Layout::new(16384, 16384, &[c8(), c8(), c8()], &[4, 5, 6]);
    let bytes = uncompressed_file(&layout, &[0; 4]);
    let error = heifer::decode(&bytes).unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
}

/// Found by review: luma without chroma was refused, although the decoder handles it.
#[test]
fn luma_only_is_decoded() {
    let layout = Layout::new(2, 1, &[c8(), c8()], &[1, 7]);
    let bytes = uncompressed_file(&layout, &[10, 200, 255, 128]);
    let image = heifer::decode(&bytes).unwrap();
    assert!(image.has_alpha && heifer::read_info(&bytes).unwrap().has_alpha);
    assert_eq!(image.data, [10, 10, 10, 255, 200, 200, 200, 128]);
}

/// Found by review: the chroma of 4:1:1 images covered only the first quarter of each row.
#[test]
fn chroma_of_411_covers_the_row() {
    let mut layout = Layout::new(8, 1, &[c8(), c8(), c8()], &[1, 2, 3]);
    layout.sampling = 3;
    let data = [100, 100, 100, 100, 100, 100, 100, 100, 128, 128, 128, 255];
    let image = heifer::decode(&uncompressed_file(&layout, &data)).unwrap();
    for x in 0..4 {
        assert_eq!(rgba(&image, x, 0), [100, 100, 100, 255]);
        assert_eq!(rgba(&image, x + 4, 0), rgba(&image, 7, 0));
    }
    assert!(rgba(&image, 7, 0)[0] > 200);
}

/// Found by review: YCbCr samples of less than 8 bits overflowed a shift.
#[test]
fn ycbcr_below_8_bits_is_decoded() {
    let c4 = Component { depth: 4, align: 1 };
    let layout = Layout::new(1, 1, &[c4; 3], &[1, 2, 3]);
    let image = heifer::decode(&uncompressed_file(&layout, &[15, 8, 8])).unwrap();
    let [r, g, b, _] = rgba(&image, 0, 0);
    assert_eq!((r, g, b), (image.max_value(), g, r));
    assert!(g >= image.max_value() - 1);
}

#[test]
fn cmyk_uncompressed_converts_to_srgb_via_icc() {
    // 2x1 pixel-interleaved CMYK image (cmpd types 13..=16) with an embedded CMYK A2B0 ICC profile.
    let mut layout = Layout::new(2, 1, &[c8(); 4], &[13, 14, 15, 16]);
    layout.interleave = 1;
    // Pixel 0: (0,0,0,0) = white; Pixel 1: (0,0,0,255) = black.
    let data = [0u8, 0, 0, 0, 0, 0, 0, 255];

    // Minimal v4 CMYK mAB profile (16-bit 2x2x2x2 CLUT -> D50 Lab).
    let mut mab = b"mAB \0\0\0\0".to_vec();
    mab.extend_from_slice(&[4, 3, 0, 0]);
    mab.extend_from_slice(&[0u8; 20]);
    let clut_off = mab.len() as u32;
    mab[24..28].copy_from_slice(&clut_off.to_be_bytes());
    mab.extend_from_slice(&[2, 2, 2, 2]);
    mab.extend_from_slice(&[0u8; 12]);
    mab.extend_from_slice(&[2, 0, 0, 0]);
    for c in 0..2 {
        for m in 0..2 {
            for y in 0..2 {
                for k in 0..2 {
                    let l = if k == 0 && c == 0 && m == 0 && y == 0 {
                        65535u16
                    } else {
                        0u16
                    };
                    mab.extend_from_slice(&l.to_be_bytes());
                    mab.extend_from_slice(&32896u16.to_be_bytes());
                    mab.extend_from_slice(&32896u16.to_be_bytes());
                }
            }
        }
    }
    let mut icc = vec![0u8; 128];
    icc[16..20].copy_from_slice(b"CMYK");
    icc[20..24].copy_from_slice(b"Lab ");
    icc[36..40].copy_from_slice(b"acsp");
    icc.extend_from_slice(&1u32.to_be_bytes());
    icc.extend_from_slice(b"A2B0");
    icc.extend_from_slice(&144u32.to_be_bytes());
    icc.extend_from_slice(&(mab.len() as u32).to_be_bytes());
    icc.extend_from_slice(&mab);

    // Build HEIF file manually with `colr` `prof` property attached.
    let mut iloc = vec![0x44, 0x00];
    iloc.extend_from_slice(&1u16.to_be_bytes());
    iloc.extend_from_slice(&1u16.to_be_bytes());
    iloc.extend_from_slice(&1u16.to_be_bytes());
    iloc.extend_from_slice(&0u16.to_be_bytes());
    iloc.extend_from_slice(&1u16.to_be_bytes());
    iloc.extend_from_slice(&0u32.to_be_bytes());
    iloc.extend_from_slice(&(data.len() as u32).to_be_bytes());

    let mut colr_body = b"prof".to_vec();
    colr_body.extend_from_slice(&icc);
    let mut ipco = ispe(layout.width, layout.height);
    ipco.extend(cmpd(&layout.types));
    ipco.extend(uncc(&layout));
    ipco.extend(bx(b"colr", &colr_body));
    let mut ipma = 1u32.to_be_bytes().to_vec();
    ipma.extend_from_slice(&1u16.to_be_bytes());
    ipma.push(4);
    ipma.extend_from_slice(&[1, 2, 3, 4]);

    let mut hdlr = vec![0; 4];
    hdlr.extend_from_slice(b"pict");
    hdlr.extend_from_slice(&[0; 13]);
    let mut iinf = 1u16.to_be_bytes().to_vec();
    iinf.extend(infe(1, b"unci"));
    let mut meta = full_box(b"hdlr", 0, 0, &hdlr);
    meta.extend(full_box(b"pitm", 0, 0, &1u16.to_be_bytes()));
    meta.extend(full_box(b"iloc", 1, 0, &iloc));
    meta.extend(full_box(b"iinf", 0, 0, &iinf));
    meta.extend(bx(
        b"iprp",
        &[bx(b"ipco", &ipco), full_box(b"ipma", 0, 0, &ipma)].concat(),
    ));
    meta.extend(bx(b"idat", &data));
    let mut bytes = bx(b"ftyp", b"mif1\0\0\0\0mif1heic");
    bytes.extend(full_box(b"meta", 0, 0, &meta));

    let coded = heifer::decode(&bytes).unwrap();
    assert_eq!(rgba(&coded, 0, 0), [0, 0, 0, 0]);
    assert_eq!(rgba(&coded, 1, 0), [0, 0, 0, 255]);

    let srgb = heifer::decode_srgb(&bytes).unwrap();
    assert!(!srgb.has_alpha);
    let p0 = rgba(&srgb, 0, 0);
    assert!(
        p0[0] >= 253 && p0[1] >= 253 && p0[2] >= 253 && p0[3] == 255,
        "{p0:?}"
    );
    assert_eq!(rgba(&srgb, 1, 0), [0, 0, 0, 255]);
}

/// 1 MiB of zeros in Brotli, without the end of the stream. It starts and ends at the same bit of
/// a byte, so repeating it gives more of them.
///
/// Made, like the endings below, from the output of `zlib.brotliCompressSync` of Node.js for
/// 1 MiB + 4 zeros and 1 MiB + 5 zeros, at quality 11 with a window of 16 bits.
#[cfg(feature = "unci-compression")]
const BROTLI_MIB: [u8; 101] = [
    0xF4, 0xFF, 0x1F, 0xF0, 0x4F, 0x00, 0xC4, 0x63, 0x81, 0x40, 0xEE, 0x7D, 0x80, 0xFE, 0xFF, 0x03,
    0xFE, 0x09, 0x80, 0x38, 0x2C, 0x02, 0xD0, 0xBD, 0x0F, 0xD0, 0xFF, 0x7F, 0xC0, 0x3F, 0x01, 0x10,
    0x87, 0x05, 0x00, 0xBA, 0xF7, 0x01, 0xFA, 0xFF, 0x0F, 0xF8, 0x27, 0x00, 0xE2, 0xB0, 0x00, 0x40,
    0xF7, 0x3E, 0x40, 0xFF, 0xFF, 0x01, 0xFF, 0x04, 0x40, 0x1C, 0x16, 0x00, 0xE8, 0xDE, 0x07, 0xE8,
    0xFF, 0x3F, 0xE0, 0x9F, 0x00, 0x88, 0xC3, 0x02, 0x00, 0xDD, 0xFB, 0x00, 0xFD, 0xFF, 0x07, 0xFC,
    0x13, 0x00, 0x71, 0x58, 0x00, 0xA0, 0x7B, 0x1F, 0xA0, 0xFF, 0xFF, 0x80, 0x7F, 0x02, 0x20, 0x0E,
    0x0B, 0x00, 0x74, 0xEF, 0x03,
];

/// The end of a stream after [`BROTLI_MIB`], with 4 or 5 more zeros.
#[cfg(feature = "unci-compression")]
const BROTLI_END_4: [u8; 8] = [0x30, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x03];
#[cfg(feature = "unci-compression")]
const BROTLI_END_5: [u8; 9] = [0x40, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03];

/// Decodes one gray pixel from Brotli data, which may expand to 1 MiB + 4 bytes.
#[cfg(feature = "unci-compression")]
fn decode_brotli_pixel(data: &[u8]) -> Result<Image, Error> {
    let mut layout = Layout::new(1, 1, &[c8()], &[0]);
    layout.compression = Some(*b"brot");
    heifer::decode(&uncompressed_file(&layout, data))
}

#[cfg(feature = "unci-compression")]
#[test]
fn brotli_data_may_expand_up_to_the_limit() {
    let exact = [&BROTLI_MIB[..], &BROTLI_END_4].concat();
    let image = decode_brotli_pixel(&exact).unwrap();
    assert_eq!(rgba(&image, 0, 0), [0, 0, 0, 255]);

    let one_more = [&BROTLI_MIB[..], &BROTLI_END_5].concat();
    let error = decode_brotli_pixel(&one_more).unwrap_err();
    assert!(
        matches!(&error, Error::Unsupported(why) if why.contains("size limit")),
        "{error}"
    );
}

/// The data expand to 8 MiB and have no end: the decoder only finds out if it goes on after the
/// limit.
#[cfg(feature = "unci-compression")]
#[test]
fn brotli_data_are_not_expanded_past_the_limit() {
    let error = decode_brotli_pixel(&BROTLI_MIB.repeat(8)).unwrap_err();
    assert!(
        matches!(&error, Error::Unsupported(why) if why.contains("size limit")),
        "{error}"
    );
}

#[cfg(feature = "unci-compression")]
#[test]
fn truncated_brotli_data_are_invalid() {
    let whole = [&BROTLI_MIB[..], &BROTLI_END_4].concat();
    for end in 0..whole.len() {
        let error = decode_brotli_pixel(&whole[..end]).unwrap_err();
        assert!(
            matches!(
                error,
                Error::Invalid("invalid brotli payload in `unci` item")
            ),
            "{end}: {error}"
        );
    }
}

/// A Deflate stream that stores `data` as they are, in its zlib wrapper if `zlib`.
#[cfg(feature = "unci-compression")]
fn stored(data: &[u8], zlib: bool) -> Vec<u8> {
    let mut out = if zlib { vec![0x78, 0x01] } else { Vec::new() };
    let count = data.chunks(0xFFFF).len();
    for (i, part) in data.chunks(0xFFFF).enumerate() {
        out.push(u8::from(i + 1 == count));
        out.extend((part.len() as u16).to_le_bytes());
        out.extend((!(part.len() as u16)).to_le_bytes());
        out.extend(part);
    }
    if zlib {
        let (a, b) = data.iter().fold((1u32, 0u32), |(a, b), &v| {
            let a = (a + u32::from(v)) % 65521;
            (a, (b + a) % 65521)
        });
        out.extend((b << 16 | a).to_be_bytes());
    }
    out
}

/// Decodes one gray pixel from Deflate data, which may expand to 1 MiB + 4 bytes.
#[cfg(feature = "unci-compression")]
fn decode_deflate_pixel(data: &[u8], zlib: bool) -> Result<Image, Error> {
    let mut layout = Layout::new(1, 1, &[c8()], &[0]);
    layout.compression = Some(if zlib { *b"zlib" } else { *b"defl" });
    heifer::decode(&uncompressed_file(&layout, data))
}

#[cfg(feature = "unci-compression")]
#[test]
fn deflate_data_may_expand_up_to_the_limit() {
    for zlib in [false, true] {
        let mut pixels = vec![7; (1 << 20) + 4];
        let image = decode_deflate_pixel(&stored(&pixels, zlib), zlib).unwrap();
        assert_eq!(rgba(&image, 0, 0), [7, 7, 7, 255]);

        pixels.push(7);
        let error = decode_deflate_pixel(&stored(&pixels, zlib), zlib).unwrap_err();
        assert!(
            matches!(&error, Error::Unsupported(why) if why.contains("size limit")),
            "{error}"
        );
    }
}

#[cfg(feature = "unci-compression")]
#[test]
fn compressed_deflate_data_are_read() {
    // `zlib.compress(bytes([7]) * 100)` of Python, with and without its wrapper.
    let data = [
        0x78, 0x9C, 0x63, 0x67, 0xA7, 0x3D, 0x00, 0x00, 0x8A, 0x7A, 0x02, 0xBD,
    ];
    for (data, zlib) in [(&data[..], true), (&data[2..8], false)] {
        let image = decode_deflate_pixel(data, zlib).unwrap();
        assert_eq!(rgba(&image, 0, 0), [7, 7, 7, 255]);
    }
}

#[cfg(feature = "unci-compression")]
#[test]
fn damaged_deflate_data_are_invalid() {
    let invalid = |data: &[u8], zlib| {
        let error = decode_deflate_pixel(data, zlib).unwrap_err();
        assert!(
            matches!(
                error,
                Error::Invalid("invalid deflate payload in `unci` item")
            ),
            "{error}"
        );
    };
    let whole = stored(&[7], false);
    for end in 0..whole.len() {
        invalid(&whole[..end], false);
    }
    let mut wrong_sum = stored(&[7], true);
    *wrong_sum.last_mut().unwrap() ^= 1;
    invalid(&wrong_sum, true);
}

/// A grid of 256×256 times the same gray pixel: item 2, whose location is `tile`, with the
/// locations of other items in `more`.
fn repeated_pixel(compression: Option<[u8; 4]>, locations: &[Vec<u8>], data: &[u8]) -> Vec<u8> {
    let mut layout = Layout::new(1, 1, &[c8()], &[0]);
    layout.compression = compression;
    let count = locations.len() as u16;
    let mut iloc = vec![0x44, 0x04];
    iloc.extend(count.to_be_bytes());
    iloc.extend(locations.concat());

    let mut ipco = [ispe(256, 256), ispe(1, 1), cmpd(&[0]), uncc(&layout)].concat();
    let mut of_tile = vec![2, 3, 4];
    if let Some(compression) = compression {
        let content = [compression, [0; 4]].concat();
        ipco.extend(full_box(b"cmpC", 0, 0, &content));
        of_tile.push(5);
    }
    let mut ipma = 2u32.to_be_bytes().to_vec();
    ipma.extend([0, 1, 1, 1, 0, 2, of_tile.len() as u8]);
    ipma.extend(of_tile);

    let mut hdlr = vec![0; 4];
    hdlr.extend_from_slice(b"pict");
    hdlr.extend_from_slice(&[0; 13]);
    let mut iinf = count.to_be_bytes().to_vec();
    iinf.extend(infe(1, b"grid"));
    iinf.extend(infe(2, b"unci"));
    for id in 3..=count {
        iinf.extend(infe(id, b"data"));
    }
    // 65,536 inputs do not fit in one reference.
    let dimg = |n: u16| {
        let mut content = vec![0, 1];
        content.extend(n.to_be_bytes());
        content.extend([0u8, 2].repeat(usize::from(n)));
        bx(b"dimg", &content)
    };
    let mut iref = dimg(255 * 256);
    for id in 3..=count {
        let content = [[0, 2], [0, 1], id.to_be_bytes()].concat();
        iref.extend(bx(b"iloc", &content));
    }
    let mut meta = full_box(b"hdlr", 0, 0, &hdlr);
    meta.extend(full_box(b"pitm", 0, 0, &1u16.to_be_bytes()));
    meta.extend(full_box(b"iloc", 1, 0, &iloc));
    meta.extend(full_box(b"iinf", 0, 0, &iinf));
    meta.extend(full_box(b"iref", 0, 0, &iref));
    let ipma = full_box(b"ipma", 0, 0, &ipma);
    meta.extend(bx(b"iprp", &[bx(b"ipco", &ipco), ipma].concat()));
    // The grid: 255 rows of 256 columns.
    let grid = [0, 0, 254, 255, 1, 0, 0, 255];
    meta.extend(bx(b"idat", &[&grid[..], data].concat()));

    let mut bytes = bx(b"ftyp", b"mif1\0\0\0\0mif1heic");
    bytes.extend(full_box(b"meta", 0, 0, &meta));
    bytes
}

/// The location of an item: its construction method, then the index, offset and length of each
/// of its extents.
fn location(id: u16, method: u16, extents: &[[u32; 3]]) -> Vec<u8> {
    let count = extents.len() as u16;
    let mut location = [id, method, 0, count].map(u16::to_be_bytes).concat();
    for value in extents.iter().flatten() {
        location.extend(value.to_be_bytes());
    }
    location
}

/// The location of the grid that [`repeated_pixel`] writes.
fn grid_location() -> Vec<u8> {
    location(1, 1, &[[0, 0, 8]])
}

/// A file of 130 kB expanded the same megabyte 65,280 times, which took 8 seconds.
#[cfg(feature = "unci-compression")]
#[test]
fn compressed_tiles_are_not_expanded_too_often() {
    let data = [&BROTLI_MIB[..], &BROTLI_END_4].concat();
    let tile = location(2, 1, &[[0, 8, data.len() as u32]]);
    let file = repeated_pixel(Some(*b"brot"), &[grid_location(), tile], &data);
    let error = heifer::decode(&file).unwrap_err();
    assert!(matches!(error, Error::Invalid(why) if why.contains("too often")));
}

#[test]
fn tiles_made_from_an_item_count_what_building_it_copies() {
    let size = 1u32 << 20;
    let data = vec![7; size as usize];
    let decode = |source: &[[u32; 3]]| {
        // The tile is the first byte of item 3.
        let tile = location(2, 2, &[[1, 0, 1]]);
        let locations = [grid_location(), tile, location(3, 1, source)];
        heifer::decode(&repeated_pixel(None, &locations, &data))
    };
    // Nothing is copied from an item in one piece.
    let image = decode(&[[0, 8, size]]).unwrap();
    assert_eq!((image.width, image.height), (256, 255));
    assert_eq!(rgba(&image, 255, 254), [7, 7, 7, 255]);
    // Joining two halves for each of the 65,280 tiles copied 64 GiB.
    let error = decode(&[[0, 8, size / 2], [0, 8, size / 2]]).unwrap_err();
    assert!(matches!(error, Error::Invalid(why) if why.contains("too often")));
}
