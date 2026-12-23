//! AVIF sequences whose pictures are predicted from each other, decoded on several threads.

use heifer_isobmff::boxes::Av1Config;
use heifer_isobmff::writer::{HeifWriter, SequenceTrack};

/// The temporal units of a test stream of the AV1 decoder: each starts with a delimiter.
fn samples(name: &str) -> Vec<Vec<u8>> {
    let path = format!(
        "{}/../heifer-av1-dec/tests/streams/{name}.obu",
        env!("CARGO_MANIFEST_DIR")
    );
    let data = std::fs::read(path).unwrap();
    let delimiter = [0x12, 0];
    assert!(data.starts_with(&delimiter));
    let mut samples: Vec<Vec<u8>> = Vec::new();
    let mut rest = &data[..];
    while !rest.is_empty() {
        // Every OBU has its size, in one or two bytes here.
        let (size, header) = match rest[1] {
            low @ 0x80.. => (usize::from(low & 0x7f) | usize::from(rest[2]) << 7, 3),
            size => (usize::from(size), 2),
        };
        assert!(rest[0] & 0b110 == 0b010 && (header == 2 || rest[2] < 0x80));
        let (obu, after) = rest.split_at(header + size);
        if obu == delimiter {
            samples.push(Vec::new());
        } else {
            samples.last_mut().unwrap().extend_from_slice(obu);
        }
        rest = after;
    }
    samples
}

/// A track of the samples of `groups`, each group starting with a key frame.
fn track(groups: &[&[Vec<u8>]]) -> SequenceTrack {
    let config = Av1Config::new(0, 0, 8, false, true, true, Vec::new());
    let mut track = SequenceTrack::new_av1(0, 0, 30, config);
    for group in groups {
        for (i, sample) in group.iter().enumerate() {
            track.add_av1_sample(sample, 1, i == 0);
        }
    }
    track
}

fn file(track: SequenceTrack) -> Vec<u8> {
    let mut writer = HeifWriter::new();
    writer.set_sequence(track);
    writer.finish()
}

/// The frames of `file` on `threads` threads, up to an error, and whether there is one.
fn decode(file: &[u8], threads: usize) -> (Vec<heifer::Image>, bool) {
    let options = heifer::Options::new().with_max_threads(threads);
    let mut images = Vec::new();
    for frame in heifer::decode_sequence_with_options(file, &options).unwrap() {
        match frame {
            Ok(image) => images.push(image),
            Err(_) => return (images, true),
        }
    }
    (images, false)
}

#[test]
fn threads_give_the_frames_of_one_thread() {
    let inter = samples("inter");
    let n = inter.len();
    assert!(n > 4, "{n} samples");
    let mut transparent = track(&[&inter]);
    transparent.set_alpha(track(&[&samples("grain_inter")[..n]]));
    let mut damaged = inter.clone();
    let middle = damaged[n / 2].len() / 2;
    damaged[n / 2].truncate(middle);
    for (case, track, frames) in [
        ("one group", track(&[&inter]), n),
        ("two groups", track(&[&inter, &inter]), 2 * n),
        ("alpha", transparent, n),
        ("damaged", track(&[&damaged]), n / 2),
        ("damaged group", track(&[&inter, &damaged]), n + n / 2),
    ] {
        let file = file(track);
        let one = decode(&file, 1);
        assert_eq!(one.0.len(), frames, "{case}");
        assert_eq!(one.1, case.starts_with("damaged"), "{case}");
        for threads in [2, 4, 9] {
            assert!(decode(&file, threads) == one, "{case}, {threads} threads");
        }
        for index in [0, frames / 2, frames - 1] {
            let image = heifer::decode_sequence_frame(&file, index).unwrap();
            assert!(image == one.0[index], "{case}, frame {index}");
        }
    }
}
