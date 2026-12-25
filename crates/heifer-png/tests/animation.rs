//! Animations made by hand, and the pixels that the specification asks for.

mod common;

use std::time::Duration;

use common::{chunk, file, ihdr, sound, unfiltered, zlib};
use heifer_png::{
    Animation, AnimationInfo, Error, Options, decode, decode_rgba8, encode_animation, read_frames,
    read_info,
};

const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 200, 0, 255];
const HALF: [u8; 4] = [0, 200, 0, 128];
const CLEAR: [u8; 4] = [0; 4];
/// Transparent, with a colour.
const HIDDEN: [u8; 4] = [9, 8, 7, 0];

const NONE: u8 = 0;
const BACKGROUND: u8 = 1;
const PREVIOUS: u8 = 2;
const SOURCE: u8 = 0;
const OVER: u8 = 1;

/// Width, height and place of a frame.
type Area = [u32; 4];
const WHOLE: Area = [4, 2, 0, 0];

fn control(sequence: u32, area: Area, delay: (u16, u16), dispose: u8, blend: u8) -> Vec<u8> {
    let mut data = sequence.to_be_bytes().to_vec();
    data.extend(area.map(u32::to_be_bytes).concat());
    data.extend([delay.0.to_be_bytes(), delay.1.to_be_bytes()].concat());
    data.extend([dispose, blend]);
    chunk(b"fcTL", &data)
}

fn frame_data(sequence: u32, data: &[u8]) -> Vec<u8> {
    chunk(b"fdAT", &[&sequence.to_be_bytes()[..], data].concat())
}

fn count(frames: u32, plays: u32) -> Vec<u8> {
    let data = [frames.to_be_bytes(), plays.to_be_bytes()].concat();
    chunk(b"acTL", &data)
}

/// Rows of RGBA pixels, compressed.
fn body(area: Area, pixels: &[[u8; 4]]) -> Vec<u8> {
    assert_eq!(pixels.len() as u32, area[0] * area[1]);
    zlib(&unfiltered(&pixels.concat(), area[0] as usize * 4))
}

struct Step {
    area: Area,
    pixels: Vec<[u8; 4]>,
    dispose: u8,
    blend: u8,
}

fn step(area: Area, pixels: &[[u8; 4]], dispose: u8, blend: u8) -> Step {
    let pixels = match pixels {
        [color] => vec![*color; (area[0] * area[1]) as usize],
        _ => pixels.to_vec(),
    };
    Step {
        area,
        pixels,
        dispose,
        blend,
    }
}

/// The chunks of a 4x2 file of these frames, of which the first is the default image.
fn chunks(steps: &[Step]) -> Vec<Vec<u8>> {
    let mut chunks = vec![ihdr(4, 2, 8, 6, false), count(steps.len() as u32, 0)];
    let mut sequence = 0;
    for (index, step) in steps.iter().enumerate() {
        let delay = (1, 10);
        chunks.push(control(
            sequence,
            step.area,
            delay,
            step.dispose,
            step.blend,
        ));
        sequence += 1;
        let data = body(step.area, &step.pixels);
        if index == 0 {
            chunks.push(chunk(b"IDAT", &data));
        } else {
            chunks.push(frame_data(sequence, &data));
            sequence += 1;
        }
    }
    chunks.push(chunk(b"IEND", &[]));
    chunks
}

/// The frames, and the error after them if there is one.
fn read(data: &[u8]) -> (Vec<Vec<[u8; 4]>>, Option<Error>) {
    let mut animation = Animation::<u8>::new(data, &Options::new())
        .unwrap()
        .expect("an animation");
    let mut frames = Vec::new();
    for frame in &mut animation {
        match sound(frame) {
            Ok(frame) => {
                assert_eq!((frame.image.width, frame.image.height), (4, 2));
                frames.push(frame.image.data.as_chunks().0.to_vec());
            }
            Err(error) => {
                assert!(animation.next().is_none(), "it stops after an error");
                return (frames, Some(error));
            }
        }
    }
    (frames, None)
}

fn play(steps: &[Step]) -> Vec<Vec<[u8; 4]>> {
    let (frames, error) = read(&file(&chunks(steps)));
    assert_eq!(error, None);
    assert_eq!(frames.len(), steps.len());
    frames
}

#[test]
fn disposal() {
    // A red picture, a blue square at (1, 0) disposed of in each way, then a green pixel.
    let square = [2, 2, 1, 0];
    let last = |dispose| {
        let steps = [
            step(WHOLE, &[RED], NONE, SOURCE),
            step(square, &[BLUE], dispose, SOURCE),
            step([1, 1, 0, 0], &[GREEN], NONE, SOURCE),
        ];
        let frames = play(&steps);
        assert_eq!(frames[0], [RED; 8]);
        let with_square = [RED, BLUE, BLUE, RED, RED, BLUE, BLUE, RED];
        assert_eq!(frames[1], with_square);
        frames[2].clone()
    };
    let expected = [GREEN, BLUE, BLUE, RED, RED, BLUE, BLUE, RED];
    assert_eq!(last(NONE), expected);
    let expected = [GREEN, CLEAR, CLEAR, RED, RED, CLEAR, CLEAR, RED];
    assert_eq!(last(BACKGROUND), expected);
    let expected = [GREEN, RED, RED, RED, RED, RED, RED, RED];
    assert_eq!(last(PREVIOUS), expected);
}

#[test]
fn the_first_frame_has_nothing_before_it() {
    // PREVIOUS is then the same as BACKGROUND.
    for dispose in [BACKGROUND, PREVIOUS] {
        let steps = [
            step(WHOLE, &[RED], dispose, SOURCE),
            step([1, 1, 3, 1], &[BLUE], NONE, OVER),
        ];
        let frames = play(&steps);
        assert_eq!(frames[0], [RED; 8]);
        let mut expected = [CLEAR; 8];
        expected[7] = BLUE;
        assert_eq!(frames[1], expected);
    }
}

#[test]
fn previous_frames_one_after_the_other() {
    let steps = [
        step(WHOLE, &[RED], NONE, SOURCE),
        step([2, 1, 0, 0], &[BLUE], PREVIOUS, SOURCE),
        step([2, 1, 1, 0], &[GREEN], PREVIOUS, SOURCE),
        step([1, 1, 3, 1], &[CLEAR], BACKGROUND, SOURCE),
        step([1, 1, 0, 1], &[BLUE], NONE, SOURCE),
    ];
    let frames = play(&steps);
    assert_eq!(frames[1], [BLUE, BLUE, RED, RED, RED, RED, RED, RED]);
    assert_eq!(frames[2], [RED, GREEN, GREEN, RED, RED, RED, RED, RED]);
    assert_eq!(frames[3], [RED, RED, RED, RED, RED, RED, RED, CLEAR]);
    assert_eq!(frames[4], [RED, RED, RED, RED, BLUE, RED, RED, CLEAR]);
}

#[test]
fn blending() {
    let under = [RED, RED, RED, HIDDEN, HIDDEN, CLEAR, HIDDEN, HALF];
    let over = [BLUE, HIDDEN, HALF, BLUE, HALF, HALF, HIDDEN, BLUE];
    let frames = |blend| {
        play(&[
            step(WHOLE, &under, NONE, SOURCE),
            step(WHOLE, &over, NONE, blend),
        ])
    };
    let source = frames(SOURCE);
    assert_eq!(source[0], under);
    assert_eq!(source[1], over);
    let blended = &frames(OVER)[1];
    // Half of green over red: 128/255 of one and 127/255 of the other.
    let mixed = blended[2];
    for (value, expected) in mixed.into_iter().zip([127u8, 100, 0, 255]) {
        assert!(value.abs_diff(expected) <= 1, "{mixed:?}");
    }
    for (index, expected) in [
        (0, BLUE),
        (1, RED),
        (3, BLUE),
        (4, HALF),
        (5, HALF),
        (7, BLUE),
    ] {
        assert_eq!(blended[index], expected, "{index}");
    }
    assert_eq!(blended[6][3], 0);
}

/// The compositing of the specification, for every pair of alphas.
#[test]
fn half_transparent_over_half_transparent() {
    for below in (0..=255).step_by(15) {
        for above in (0..=255).step_by(5) {
            let (under, over) = ([200, 10, 90, below], [30, 250, 91, above]);
            let steps = [
                step(WHOLE, &[under], NONE, SOURCE),
                step(WHOLE, &[over], NONE, OVER),
            ];
            let pixel = play(&steps)[1][0];
            let (a, b) = (f64::from(above) / 255.0, f64::from(below) / 255.0);
            let alpha = a + b * (1.0 - a);
            assert!((f64::from(pixel[3]) - alpha * 255.0).abs() <= 1.0);
            if alpha == 0.0 {
                continue;
            }
            for channel in 0..3 {
                let (over, under) = (f64::from(over[channel]), f64::from(under[channel]));
                let value = (over * a + under * b * (1.0 - a)) / alpha;
                let error = (f64::from(pixel[channel]) - value).abs();
                assert!(error <= 1.0, "{above} over {below}: {pixel:?}, not {value}");
            }
        }
    }
}

#[test]
fn a_default_image_outside_of_the_animation() {
    let small = [1, 1, 2, 1];
    let data = file(&[
        ihdr(4, 2, 8, 6, false),
        count(2, 5),
        chunk(b"IDAT", &body(WHOLE, &[GREEN; 8])),
        control(0, WHOLE, (1, 10), NONE, SOURCE),
        frame_data(1, &body(WHOLE, &[RED; 8])),
        control(2, small, (1, 10), NONE, SOURCE),
        frame_data(3, &body(small, &[BLUE])),
        chunk(b"IEND", &[]),
    ]);
    let expected = AnimationInfo {
        frames: 2,
        plays: 5,
    };
    assert_eq!(read_info(&data).unwrap().animation, Some(expected));
    assert_eq!(decode_rgba8(&data).unwrap().data, [GREEN; 8].concat());
    let (frames, error) = read(&data);
    assert_eq!(error, None);
    assert_eq!(frames[0], [RED; 8]);
    assert_eq!(frames[1], [RED, RED, RED, RED, RED, RED, BLUE, RED]);
    assert_eq!(frames.len(), 2);

    // Without the green: its first frame may then be smaller than the image.
    let data = file(&[
        ihdr(4, 2, 8, 6, false),
        count(1, 0),
        chunk(b"IDAT", &body(WHOLE, &[GREEN; 8])),
        control(0, small, (1, 10), NONE, OVER),
        frame_data(1, &body(small, &[BLUE])),
        chunk(b"IEND", &[]),
    ]);
    let mut expected = [CLEAR; 8];
    expected[6] = BLUE;
    assert_eq!(read(&data), (vec![expected.to_vec()], None));
}

#[test]
fn delays() {
    for (delay, expected) in [
        ((1, 10), Duration::from_millis(100)),
        // A denominator of 0 is one of 100.
        ((7, 0), Duration::from_millis(70)),
        ((0, 10), Duration::ZERO),
        ((65535, 1), Duration::from_secs(65535)),
        ((1, 3), Duration::from_secs(1) / 3),
    ] {
        let data = file(&[
            ihdr(4, 2, 8, 6, false),
            count(1, 0),
            control(0, WHOLE, delay, NONE, SOURCE),
            chunk(b"IDAT", &body(WHOLE, &[RED; 8])),
            chunk(b"IEND", &[]),
        ]);
        let mut animation = Animation::<u8>::new(&data, &Options::new())
            .unwrap()
            .unwrap();
        let read = animation.next().unwrap().unwrap().delay;
        assert!(
            read.abs_diff(expected) <= Duration::from_nanos(1),
            "{read:?}"
        );
    }
}

/// Frames in several chunks, with others between the frames, and between the parts of the second.
#[test]
fn data_in_pieces() {
    let whole = body(WHOLE, &[RED, BLUE, GREEN, HALF, HALF, GREEN, BLUE, RED]);
    let mut chunks = vec![
        ihdr(4, 2, 8, 6, false),
        count(2, 0),
        control(0, WHOLE, (1, 10), NONE, SOURCE),
    ];
    chunks.extend(whole.iter().map(|byte| chunk(b"IDAT", &[*byte])));
    chunks.push(chunk(b"tEXt", b"Title\0between"));
    chunks.push(control(1, WHOLE, (1, 10), NONE, SOURCE));
    let pieces = whole.iter().zip(2..);
    chunks.extend(pieces.map(|(byte, sequence)| frame_data(sequence, &[*byte])));
    chunks.insert(chunks.len() - 5, chunk(b"tEXt", b"Title\0inside"));
    chunks.push(chunk(b"tEXt", b"Title\0after"));
    chunks.push(chunk(b"IEND", &[]));
    let data = file(&chunks);
    assert_eq!(read_frames(&data).unwrap().len(), 2);
    let (frames, error) = read(&data);
    assert_eq!(error, None);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0], frames[1]);
    assert_eq!(frames[0][..4], [RED, BLUE, GREEN, HALF]);
}

/// Every frame has the depth, the palette and the interlacing of the file.
#[test]
fn frames_of_other_types() {
    // Two bits of palette, interlaced: a pixel of 1x1 has one pass, one of 2x1 has two.
    let data = file(&[
        ihdr(4, 2, 2, 3, true),
        count(2, 0),
        chunk(b"PLTE", &[255, 0, 0, 0, 0, 255, 0, 200, 0]),
        chunk(b"tRNS", &[255, 255, 128]),
        control(0, WHOLE, (1, 10), NONE, SOURCE),
        // Passes 1, 4, 6 and 7 of four pixels a row: x = 0; x = 2; x = 1 and 3; the second row.
        chunk(b"IDAT", &zlib(&[0, 0, 0, 0, 0, 0, 0, 0b0101_0101])),
        control(1, [2, 1, 1, 0], (1, 10), NONE, SOURCE),
        frame_data(2, &zlib(&[0, 0b0100_0000, 0, 0b1000_0000])),
        chunk(b"IEND", &[]),
    ]);
    let (frames, error) = read(&data);
    assert_eq!(error, None);
    assert_eq!(frames[0], [RED, RED, RED, RED, BLUE, BLUE, BLUE, BLUE]);
    assert_eq!(frames[1], [RED, BLUE, HALF, RED, BLUE, BLUE, BLUE, BLUE]);

    // 16 bits.
    let rows = |level: u8| [[0, level, 1, level, 2], [0, level, 3, level, 4]].concat();
    let data = file(&[
        ihdr(2, 2, 16, 0, false),
        count(2, 0),
        control(0, [2, 2, 0, 0], (1, 10), NONE, SOURCE),
        chunk(b"IDAT", &zlib(&rows(1))),
        control(1, [1, 1, 1, 0], (1, 10), NONE, OVER),
        frame_data(2, &zlib(&[0, 9, 9])),
        chunk(b"IEND", &[]),
    ]);
    let frames = Animation::<u16>::new(&data, &Options::new())
        .unwrap()
        .unwrap();
    let grays: Vec<Vec<u16>> = frames
        .map(|frame| {
            let image = frame.unwrap().image;
            assert_eq!(image.bit_depth, 16);
            image.data.iter().copied().step_by(4).collect()
        })
        .collect();
    assert_eq!(grays[0], [0x101, 0x102, 0x103, 0x104]);
    assert_eq!(grays[1], [0x101, 0x909, 0x103, 0x104]);
}

fn three() -> Vec<Vec<u8>> {
    chunks(&[
        step(WHOLE, &[RED], NONE, SOURCE),
        step([1, 1, 1, 1], &[BLUE], NONE, SOURCE),
        step([1, 1, 2, 1], &[GREEN], NONE, SOURCE),
    ])
}

/// What is wrong in an animation does not take the image from those who only want it, nor the
/// frames before.
#[test]
fn damaged_animations() {
    // Header, count, then the control and the data of each frame, and the end.
    let good = three();
    assert_eq!(good.len(), 9);
    let (all, _) = read(&file(&good));
    let expect = |chunks: &[Vec<u8>], most: usize, what: &str| {
        let data = file(chunks);
        assert_eq!(
            decode_rgba8(&data).unwrap().data,
            [RED; 8].concat(),
            "{what}"
        );
        let (frames, error) = read(&data);
        assert_eq!(frames.len(), most, "{what}");
        assert_eq!(frames, all[..most], "{what}");
        assert!(error.is_some(), "{what}");
    };
    let with = |index: usize, chunk: Vec<u8>| {
        let mut chunks = good.clone();
        chunks[index] = chunk;
        chunks
    };
    let blue = body([1, 1, 0, 0], &[BLUE]);
    let place = |area, dispose, blend| control(1, area, (1, 10), dispose, blend);

    expect(&with(5, frame_data(3, &blue)), 1, "a number too many");
    expect(&with(5, frame_data(1, &blue)), 1, "a number twice");
    let area = [1, 1, 1, 1];
    let late = control(4, area, (1, 10), NONE, SOURCE);
    expect(&with(4, late), 1, "a control with a wrong number");
    let mut swapped = good.clone();
    swapped.swap(4, 6);
    swapped.swap(5, 7);
    expect(&swapped, 1, "frames in the wrong order");

    for area in [
        [4, 2, 1, 0],
        [4, 2, 0, 1],
        [5, 1, 0, 0],
        [1, 1, 4, 0],
        [1, 1, u32::MAX, 0],
        [0, 1, 0, 0],
        [1, 0, 0, 0],
        [u32::MAX, u32::MAX, 2, 2],
    ] {
        expect(
            &with(4, place(area, NONE, SOURCE)),
            1,
            "outside of the image",
        );
    }
    expect(
        &with(4, place([1, 1, 1, 1], 3, SOURCE)),
        1,
        "a disposal of 3",
    );
    expect(&with(4, place([1, 1, 1, 1], NONE, 2)), 1, "a blending of 2");
    expect(&with(5, frame_data(2, &blue[..4])), 1, "data cut short");
    expect(&with(5, chunk(b"fdAT", &[0, 0])), 1, "no number");
    let mut bad = good.clone();
    let end = bad[5].len() - 1;
    bad[5][end] ^= 1;
    expect(&bad, 1, "a wrong checksum");
    let without = |index: usize| {
        let mut chunks = good.clone();
        chunks.remove(index);
        chunks
    };
    expect(&without(5), 1, "a frame without data");
    expect(&without(4), 1, "data without a control");

    // Fewer frames than announced, then more.
    expect(&with(1, count(4, 0)), 3, "a frame that is not there");
    let (frames, _) = read(&file(&with(1, count(2, 0))));
    assert_eq!(frames, all[..2]);
}

#[test]
fn counts_that_make_no_animation() {
    let good = three();
    let image = [RED; 8].concat();
    for (what, change) in [
        ("no count", vec![]),
        ("no frames", vec![count(0, 0)]),
        ("a short count", vec![chunk(b"acTL", &[0, 0, 0, 3])]),
    ] {
        let mut chunks = good.clone();
        chunks.splice(1..2, change);
        let data = file(&chunks);
        assert_eq!(decode_rgba8(&data).unwrap().data, image, "{what}");
        assert_eq!(read_info(&data).unwrap().animation, None, "{what}");
        let animation = Animation::<u8>::new(&data, &Options::new());
        assert!(animation.unwrap().is_none(), "{what}");
    }
    // The count must come before the image.
    let mut chunks = good;
    let count = chunks.remove(1);
    chunks.insert(3, count);
    let data = file(&chunks);
    assert_eq!(decode(&data).unwrap().to_rgba8(), image);
    assert_eq!(read_info(&data).unwrap().animation, None);
}

/// Hand-made frames, encoded again.
#[test]
fn frames_encoded_again() {
    let steps = [
        step(WHOLE, &[HALF], BACKGROUND, SOURCE),
        step([2, 2, 1, 0], &[HALF], PREVIOUS, OVER),
        step([2, 1, 0, 0], &[HALF], NONE, OVER),
        step([3, 1, 0, 0], &[HALF], NONE, OVER),
    ];
    let data = file(&chunks(&steps));
    let frames = |data: &[u8]| -> Vec<_> {
        let frames = Animation::<u8>::new(data, &Options::new()).unwrap();
        frames.unwrap().map(|frame| frame.unwrap()).collect()
    };
    let first = frames(&data);
    let again = encode_animation(&first, &Default::default()).unwrap();
    let again = frames(&again);
    assert_eq!(again.len(), first.len());
    for (first, again) in first.iter().zip(&again) {
        assert_eq!(first.image.data, again.image.data);
        assert_eq!(first.delay, again.delay);
    }
}
