//! Integration tests for reader sRGB decoding, colour fallback, and bounded-memory preview
//! decoding.

use std::io::Cursor;
use std::path::Path;

#[cfg(all(feature = "heic-encoder", feature = "color"))]
use heifer::{Error, ReadError};
use heifer::{
    Image, Options, PreviewOptions, decode_preview_rgba8, decode_reader_preview_rgba8, decode_rgba8,
};
#[cfg(feature = "color")]
use heifer::{decode_reader_srgb_rgba8, decode_srgb_rgba8};

fn fixture(name: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name);
    std::fs::read(path).ok()
}

fn reference_downscale(src: &Image<u8>, dst_w: u32, dst_h: u32) -> Image<u8> {
    let mut accum = vec![[0u64; 5]; dst_w as usize * dst_h as usize];
    for y in 0..src.height {
        let oy = (u64::from(y) * u64::from(dst_h) / u64::from(src.height)) as usize;
        for x in 0..src.width {
            let ox = (u64::from(x) * u64::from(dst_w) / u64::from(src.width)) as usize;
            let s = (y as usize * src.width as usize + x as usize) * 4;
            let a = &mut accum[oy * dst_w as usize + ox];
            a[0] += u64::from(src.data[s]);
            a[1] += u64::from(src.data[s + 1]);
            a[2] += u64::from(src.data[s + 2]);
            a[3] += u64::from(src.data[s + 3]);
            a[4] += 1;
        }
    }
    let mut data = Vec::with_capacity(dst_w as usize * dst_h as usize * 4);
    for a in accum {
        let half = a[4] / 2;
        data.push(((a[0] + half) / a[4]) as u8);
        data.push(((a[1] + half) / a[4]) as u8);
        data.push(((a[2] + half) / a[4]) as u8);
        data.push(((a[3] + half) / a[4]) as u8);
    }
    Image::new(dst_w, dst_h, 8, src.has_alpha, data)
}

#[cfg(feature = "color")]
#[test]
fn decode_reader_srgb_rgba8_matches_slice() {
    for name in [
        "single_image.heic",
        "grid.heic",
        "real/heif_other__pug.heic",
        "real/heif_other__arrow.heic",
    ] {
        let Some(bytes) = fixture(name) else { continue };
        let opts = Options::new();
        let from_slice = decode_srgb_rgba8(&bytes, &opts).unwrap();
        let from_reader = decode_reader_srgb_rgba8(Cursor::new(&bytes), &opts).unwrap();
        assert_eq!(from_reader.width, from_slice.width, "{name}");
        assert_eq!(from_reader.height, from_slice.height, "{name}");
        assert_eq!(from_reader.has_alpha, from_slice.has_alpha, "{name}");
        assert!(from_reader.data == from_slice.data, "{name} pixels differ");
    }
}

#[cfg(all(feature = "heic-encoder", feature = "color"))]
#[test]
fn fallback_to_coded_color_returns_coded_pixels_for_unsupported_icc() {
    let mut pixels = Vec::with_capacity(16 * 16 * 4);
    for y in 0..16u16 {
        for x in 0..16u16 {
            pixels.extend_from_slice(&[x * 16, y * 16, 128, 255]);
        }
    }
    let src = Image::new(16, 16, 8, false, pixels);
    // Minimal invalid/non-RGB ICC profile bytes that `icc::Profile::parse` rejects as Unsupported.
    let mut meta = heifer::Metadata::new();
    meta.icc_profile = Some(b"not-a-valid-rgb-icc-profile".to_vec());
    let heic =
        heifer::encode_with_metadata(&src, &meta, &heifer::EncodeOptions::new().with_quality(90))
            .unwrap();

    // Strict mode (default) rejects the unsupported ICC profile.
    assert!(matches!(
        decode_srgb_rgba8(&heic, &Options::new()),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        decode_reader_srgb_rgba8(Cursor::new(&heic), &Options::new()),
        Err(ReadError::Heif(Error::Unsupported(_)))
    ));

    // Fallback mode returns the exact coded pixels without re-decoding.
    let fallback_opts = Options::new().with_fallback_to_coded_color(true);
    let coded = decode_rgba8(&heic, &Options::new()).unwrap();
    let srgb_slice = decode_srgb_rgba8(&heic, &fallback_opts).unwrap();
    let srgb_reader = decode_reader_srgb_rgba8(Cursor::new(&heic), &fallback_opts).unwrap();
    assert!(srgb_slice.data == coded.data);
    assert!(srgb_reader.data == coded.data);

    // Preview with fallback also succeeds.
    let preview = decode_preview_rgba8(
        &heic,
        &PreviewOptions::new(8, 8).with_decode_options(fallback_opts),
    )
    .unwrap();
    assert_eq!((preview.width, preview.height), (8, 8));
}

#[test]
fn preview_matches_full_decode_downscale_and_reader() {
    for name in [
        "single_image.heic",
        "mirrored.heic",
        "predicted.heic",
        "alpha.heic",
        "iden_rotated.heic",
        "grid.heic",
        "real/heif_other__pug.heic",
        "real/heif_other__arrow.heic",
    ] {
        let Some(bytes) = fixture(name) else { continue };
        let full = decode_rgba8(&bytes, &Options::new()).unwrap();

        let opts_par = PreviewOptions::new(320, 320).with_to_srgb(false);
        let opts_seq = opts_par.with_decode_options(Options::new().with_max_threads(1));

        let preview_par = decode_preview_rgba8(&bytes, &opts_par).unwrap();
        let preview_seq = decode_preview_rgba8(&bytes, &opts_seq).unwrap();
        let preview_reader = decode_reader_preview_rgba8(Cursor::new(&bytes), &opts_par).unwrap();

        assert!(preview_par.width <= 320 && preview_par.height <= 320);
        assert_eq!(preview_par.width, preview_seq.width, "{name}");
        assert_eq!(preview_par.height, preview_seq.height, "{name}");
        assert!(preview_par.data == preview_seq.data, "{name} seq vs par");
        assert!(
            preview_par.data == preview_reader.data,
            "{name} reader vs slice"
        );

        let expected = reference_downscale(&full, preview_par.width, preview_par.height);
        if preview_par.data != expected.data {
            let (i, (&a, &b)) = preview_par
                .data
                .iter()
                .zip(&expected.data)
                .enumerate()
                .find(|(_, (a, b))| a != b)
                .unwrap();
            panic!(
                "{name} preview ({}x{}) differs from full decode ({}x{}) + downscale at byte {i} (px {},{} ch {}): got {a}, expected {b}",
                preview_par.width,
                preview_par.height,
                full.width,
                full.height,
                (i / 4) % preview_par.width as usize,
                (i / 4) / preview_par.width as usize,
                i % 4,
            );
        }
    }
}

#[test]
fn preview_decodes_200mp_under_tight_per_tile_pixel_limit() {
    let Some(bytes) = fixture("real/heif_special__200MP.heic") else {
        return;
    };
    // 1 MP limit rejects the 200 MP full canvas decode...
    let tight = Options::new().with_max_pixels(1_000_000);
    assert!(decode_rgba8(&bytes, &tight).is_err());

    // ...but tile-by-tile preview decodes 512x512 tiles directly into a 512px-bounded preview.
    let preview_opts = PreviewOptions::new(512, 512)
        .with_to_srgb(cfg!(feature = "color"))
        .with_decode_options(tight.with_fallback_to_coded_color(true));
    let preview = decode_preview_rgba8(&bytes, &preview_opts).unwrap();
    assert_eq!((preview.width, preview.height), (384, 512));
    assert_eq!(preview.data.len(), 384 * 512 * 4);
}

#[test]
fn preview_preserves_alpha_and_never_upscales() {
    let Some(bytes) = fixture("real/heif__RGBA_8__128x128.heif") else {
        return;
    };
    let info = heifer::read_info(&bytes).unwrap();
    let no_upscale = decode_preview_rgba8(
        &bytes,
        &PreviewOptions::new(10_000, 10_000).with_to_srgb(cfg!(feature = "color")),
    )
    .unwrap();
    assert_eq!(
        (no_upscale.width, no_upscale.height),
        (info.width, info.height)
    );
    assert!(no_upscale.has_alpha);

    let small = decode_preview_rgba8(
        &bytes,
        &PreviewOptions::new(64, 64).with_to_srgb(cfg!(feature = "color")),
    )
    .unwrap();
    assert!(small.width <= 64 && small.height <= 64);
    assert!(small.has_alpha);
}

#[cfg(feature = "avif")]
#[test]
fn avif_grid_supports_multithread_and_bounded_preview() {
    let Some(bytes) = fixture("avif/Summer_in_Tomsk_720p_5x4_grid.avif") else {
        return;
    };
    let seq = decode_rgba8(&bytes, &Options::new().with_max_threads(1)).unwrap();
    let par = decode_rgba8(&bytes, &Options::new()).unwrap();
    assert_eq!(seq, par);

    let preview_opts = PreviewOptions::new(320, 240).with_to_srgb(cfg!(feature = "color"));
    let preview = decode_preview_rgba8(&bytes, &preview_opts).unwrap();
    let preview_reader = decode_reader_preview_rgba8(Cursor::new(&bytes), &preview_opts).unwrap();
    assert_eq!(preview, preview_reader);
    assert!(preview.width <= 320 && preview.height <= 240);

    #[cfg(feature = "color")]
    let full = decode_srgb_rgba8(&bytes, &Options::new()).unwrap();
    #[cfg(not(feature = "color"))]
    let full = par;
    let expected = reference_downscale(&full, preview.width, preview.height);
    assert_eq!(preview.data, expected.data);
}

#[cfg(feature = "heic-encoder")]
fn encoded_grid(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            rgba.extend_from_slice(&pixel(x, y));
        }
    }
    heifer::encode_rgba8(width, height, &rgba, &heifer::EncodeOptions::new()).unwrap()
}

#[cfg(feature = "heic-encoder")]
#[test]
fn grid_preview_matches_u64_reference_at_many_sizes() {
    // 2 × 2 tiles of 1088×832, cut short on the right and at the bottom.
    let bytes = encoded_grid(2100, 1540, |x, y| {
        [(x * 7 + y) as u8, (x ^ y) as u8, (y * 3) as u8, 255]
    });
    let full = decode_rgba8(&bytes, &Options::new()).unwrap();
    assert_eq!((full.width, full.height), (2100, 1540));
    for (max_w, max_h) in [
        (1, 1),
        (3, 3),
        (97, 61),
        (320, 320),
        (600, 600),
        (1200, 1200),
    ] {
        // A limit just under the full image makes the whole-image fallback fail, so the grid
        // path runs.
        let tile_limit = Options::new().with_max_pixels(2100 * 1540 - 1);
        let opts = PreviewOptions::new(max_w, max_h)
            .with_to_srgb(false)
            .with_decode_options(tile_limit);
        for opts in [
            opts,
            opts.with_decode_options(tile_limit.with_max_threads(1)),
        ] {
            let preview = decode_preview_rgba8(&bytes, &opts).unwrap();
            let expected = reference_downscale(&full, preview.width, preview.height);
            assert!(preview.data == expected.data, "{max_w}x{max_h}");
        }
    }
}

/// A single picture that is cropped, as its size is odd, and large enough to be drawn as its rows
/// are decoded.
#[cfg(feature = "heic-encoder")]
#[test]
fn single_preview_is_the_mean_of_the_picture() {
    let (width, height) = (1301, 901);
    let pixels = (0..height).flat_map(|y| {
        (0..width).flat_map(move |x| [(x * 7 + y) as u8, (x ^ y) as u8, (y * 3) as u8, 255])
    });
    let pixels: Vec<u8> = pixels.collect();
    let options = heifer::EncodeOptions::new();
    let bytes = heifer::encode_rgba8(width, height, &pixels, &options).unwrap();
    let full = decode_rgba8(&bytes, &Options::new()).unwrap();
    for size in [1, 97, 640, 1300, 1301] {
        for threads in [1, 4] {
            let options = PreviewOptions::new(size, 0)
                .with_to_srgb(false)
                .with_decode_options(Options::new().with_max_threads(threads));
            let preview = decode_preview_rgba8(&bytes, &options).unwrap();
            assert_eq!(preview.width, size);
            let expected = reference_downscale(&full, preview.width, preview.height);
            assert!(preview.data == expected.data, "{size}, {threads} threads");
        }
    }
    // A picture cut short has no preview.
    let cut = &bytes[..bytes.len() - 100];
    assert!(
        decode_preview_rgba8(
            cut,
            &PreviewOptions::new(97, 0).with_to_srgb(cfg!(feature = "color"))
        )
        .is_err()
    );
}

#[cfg(feature = "heic-encoder")]
#[test]
fn grid_preview_uses_u64_sums_where_u32_would_overflow() {
    // 4105 × 4104 = 16,846,920 pixels averaged into one: their 8-bit sums exceed `u32::MAX`.
    let bytes = encoded_grid(4105, 4104, |_, _| [255, 255, 255, 255]);
    let full = decode_rgba8(&bytes, &Options::new()).unwrap();
    for (max_w, max_h) in [(1, 1), (2, 1)] {
        let opts = PreviewOptions::new(max_w, max_h)
            .with_to_srgb(false)
            .with_decode_options(Options::new().with_max_pixels(1088 * 1088)); // one tile
        let preview = decode_preview_rgba8(&bytes, &opts).unwrap();
        let expected = reference_downscale(&full, preview.width, preview.height);
        assert_eq!(preview.data, expected.data, "{max_w}x{max_h}");
    }
}
