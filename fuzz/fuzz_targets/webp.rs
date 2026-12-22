//! WebP files from arbitrary bytes, still and animated: must never panic, and any number of threads
//! must give the same pixels, or the same error.
#![no_main]
use heifer::DecodeControl;
use heifer_webp_dec::container::{Bitstream, WebpFile};
use heifer_webp_dec::{animation, decode_with_threads, vp8};
use libfuzzer_sys::fuzz_target;

/// Pictures of 512×512: a lossy one uses a thread for each 120 macroblocks, so up to 6.
const MAX_PIXELS: u64 = 1 << 18;

/// Pixels of the canvases to compose for an animation.
const MAX_ANIMATION_PIXELS: u64 = 1 << 20;

fuzz_target!(|data: &[u8]| {
    let Ok(file) = WebpFile::parse(data) else {
        return;
    };
    // The bytes choose the number of threads: rows change hands differently with each.
    let threads = 2 + data.iter().fold(0, |sum: usize, &b| sum + usize::from(b)) % 5;
    let image = decode_with_threads(data, MAX_PIXELS, 1);
    assert!(
        image == decode_with_threads(data, MAX_PIXELS, threads),
        "{threads} threads change the image"
    );

    // The conversion to RGBA row by row must give the pixels of the whole planes.
    let first = &file.frames[0];
    if let Bitstream::Lossy(data) = first.bitstream {
        let planes = vp8::decode_with_threads(data, MAX_PIXELS, threads);
        let direct = vp8::decode_rgba_with_threads(data, MAX_PIXELS, threads);
        assert!(planes.map(|p| p.to_rgba()) == direct.map(|d| d.rgba));
    }

    if file.animation.is_some() {
        let frames = |threads| {
            let frames = animation::frames(&file, MAX_PIXELS, threads, &DecodeControl::new())?;
            let canvas = u64::from(file.width) * u64::from(file.height);
            let count = MAX_ANIMATION_PIXELS / canvas;
            Ok::<_, heifer_webp_dec::Error>(frames.take(count as usize).collect::<Vec<_>>())
        };
        assert!(
            frames(1) == frames(threads),
            "{threads} threads change the animation"
        );
    }
});
