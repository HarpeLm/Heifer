//! Full decoding of arbitrary bytes as a HEIF file, and IPTC parsing: must never panic.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let options = heifer::Options::new()
        .with_max_threads(1)
        .with_max_pixels(1 << 17);
    let from_slice = heifer::decode_with_options(data, &options);
    // The reader path must agree with the slice path.
    let from_reader = heifer::decode_reader_with_options(std::io::Cursor::new(data), &options);
    if let (Ok(a), Ok(b)) = (&from_slice, &from_reader) {
        assert_eq!(a, b, "reader and slice decodes differ");
    }
    // Accepting damaged tiles must change nothing in the files that decode without it.
    let control = heifer::DecodeControl::new().with_damaged_tiles();
    let partial = heifer::decode_with_control(data, &options, &control);
    if let Ok(whole) = from_slice {
        assert_eq!(partial.ok(), Some(whole), "damaged tiles in a whole file");
        assert_eq!(control.damaged_tiles(), 0);
    }
    // IPTC: from the file, and the bytes themselves as an IIM block.
    if let Ok(Some(seq)) = heifer::read_sequence(data) {
        // Frames are in display order: exercise frame 0, frame 1 (reordering / `ctts`), and
        // the last frame (decoding from its preceding keyframe) with bounded memory.
        if !seq.frames.is_empty() {
            let _ = heifer::decode_sequence_frame_with_options(data, 0, &options);
        }
        if seq.frames.len() > 1 {
            let _ = heifer::decode_sequence_frame_with_options(data, 1, &options);
            // A WebP frame (track 0) needs all those before it, and 400 KB hold 6,000 of them:
            // the last one took 12 s.
            let end = if seq.track_id == 0 { 16 } else { usize::MAX };
            let last = end.min(seq.frames.len() - 1);
            let _ = heifer::decode_sequence_frame_with_options(data, last, &options);
        }
        if let Ok(frames) = heifer::decode_sequence_with_options(data, &options) {
            for frame in frames.take(8) {
                let _ = frame;
            }
        }
        if let Ok(views) = heifer::decode_sequence_views_with_options(data, &options) {
            for frame in views.take(4) {
                let _ = frame;
            }
        }
    }
    if let Ok(Some(block)) = heifer::read_iptc(data) {
        let _ = heifer::Iptc::parse(&block).map(|i| (i.caption(), i.keywords()));
    }
    let _ = heifer::Iptc::parse(data).map(|i| (i.caption(), i.keywords(), i.date_created()));
});
