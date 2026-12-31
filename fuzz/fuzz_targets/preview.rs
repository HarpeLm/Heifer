//! Differential fuzz target for bounded-memory preview decoding (`decode_preview_rgba8`,
//! `decode_reader_preview_rgba8`) and reader sRGB decoding (`decode_reader_srgb_rgba8`,
//! `Options::fallback_to_coded_color`).
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let decode = heifer::Options::new()
        .with_max_threads(1)
        .with_max_pixels(1 << 17)
        .with_fallback_to_coded_color(true);

    // Bounded-memory preview: slice vs reader parity, with sRGB conversion + fallback.
    let preview_opts = heifer::PreviewOptions::new(128, 128)
        .with_decode_options(decode)
        .with_max_canvas_pixels(1 << 19)
        .with_to_srgb(true);
    let from_slice = heifer::decode_preview_rgba8(data, &preview_opts);
    let from_reader =
        heifer::decode_reader_preview_rgba8(std::io::Cursor::new(data), &preview_opts);
    if let (Ok(a), Ok(b)) = (&from_slice, &from_reader) {
        assert_eq!(a, b, "decode_preview_rgba8 and reader differ");
    }
    // Accepting damaged tiles must change nothing in the files that decode without it.
    let control = heifer::DecodeControl::new().with_damaged_tiles();
    let partial = heifer::decode_preview_rgba8_with_control(data, &preview_opts, &control);
    if let Ok(img) = &from_slice {
        assert_eq!(
            partial.as_ref().ok(),
            Some(img),
            "damaged tiles in a whole file"
        );
        assert_eq!(control.damaged_tiles(), 0);
        assert!(img.width > 0 && img.width <= 128);
        assert!(img.height > 0 && img.height <= 128);
        assert_eq!(img.data.len(), img.width as usize * img.height as usize * 4);
    }

    // Raw coded-color preview path (`to_srgb = false`).
    let raw_preview = preview_opts.with_to_srgb(false);
    if let Ok(img) = heifer::decode_preview_rgba8(data, &raw_preview) {
        assert!(img.width > 0 && img.width <= 128);
        assert!(img.height > 0 && img.height <= 128);
        assert_eq!(img.data.len(), img.width as usize * img.height as usize * 4);
    }

    // Full sRGB RGBA8 slice vs reader parity with ICC fallback enabled.
    let srgb_slice = heifer::decode_srgb_rgba8(data, &decode);
    let srgb_reader = heifer::decode_reader_srgb_rgba8(std::io::Cursor::new(data), &decode);
    if let (Ok(a), Ok(b)) = (&srgb_slice, &srgb_reader) {
        assert_eq!(
            a, b,
            "decode_srgb_rgba8 and decode_reader_srgb_rgba8 differ"
        );
    }

    // Thumbnails, JPEG ones included.
    let thumbnail = heifer::decode_thumbnail_srgb_rgba8(data, &decode);
    let from_reader =
        heifer::decode_thumbnail_reader_srgb_rgba8(std::io::Cursor::new(data), &decode);
    if let (Ok(a), Ok(b)) = (&thumbnail, &from_reader) {
        assert_eq!(a, b, "thumbnails of a slice and of a reader differ");
    }

    // A `Viewer` shows the same pixels, from its tiles, then from those it kept.
    if let (Ok(whole), Ok(mut viewer)) = (
        &srgb_slice,
        heifer::Viewer::open_with_options(data.to_vec(), decode),
    ) {
        let all = heifer::Region::new(0, 0, u32::MAX, u32::MAX);
        let part = heifer::Region::new(whole.width / 3, whole.height / 3, 100, 100);
        for _ in 0..2 {
            let control = heifer::DecodeControl::new();
            if let Ok(view) = viewer.view(part, (0, 0), &control) {
                let (w, h) = (view.width, view.height);
                assert_eq!(view, whole.crop(part.x, part.y, w, h), "part of a view");
            }
            if let Ok(view) = viewer.view(all, (0, 0), &control) {
                assert_eq!(&view, whole, "Viewer and decode_srgb_rgba8 differ");
            }
            let _ = viewer.view(all, (7, 5), &control);
        }
    }
});
