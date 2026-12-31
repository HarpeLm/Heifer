//! `random-hevc HM FROM COUNT`: makes a stream from each seed, and compares the samples of
//! heifer with those of `HM`, the decoder of the reference software (`TAppDecoder`).
//!
//! Streams that differ are written to the folder `different`, and the program then fails.

mod bits;
mod params;
mod stream;

use std::path::Path;
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::{env, error::Error, fs, panic, thread};

use heifer_hevc_dec::decoder::{
    DecodeOptions, DecodeWorkspace, decode_picture, decode_picture_view_into,
};
use heifer_hevc_dec::recon::DecodedFrameView;
use heifer_hevc_dec::{Frame, SequenceDecoder, access_units};
use stream::Stream;

fn main() -> Result<ExitCode, Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [hm, from, count] = &args[..] else {
        return Err("usage: random-hevc HM FROM COUNT".into());
    };
    let (from, count): (u64, u64) = (from.parse()?, count.parse()?);
    let hm = fs::canonicalize(hm)?;
    let folder = Path::new("different");
    let work = env::temp_dir().join(format!("random-hevc-{}", std::process::id()));
    fs::create_dir_all(&work)?;

    let next = AtomicU64::new(from);
    let [same, pictures, empty, different] = [const { AtomicU64::new(0) }; 4];
    let run = |seed: u64| {
        // Half of the streams have any bit depth, half the tools for screen content, and an eighth
        // colour planes coded apart.
        let made = panic::catch_unwind(|| {
            stream::stream(seed, seed % 2 == 1, seed % 4 > 1, seed % 32 < 4)
        });
        let (data, result) = match &made {
            Ok(stream) if stream.pictures == 0 => {
                empty.fetch_add(1, Relaxed);
                return;
            }
            Ok(stream) => (&stream.data[..], compare(stream, &hm, &work, seed)),
            Err(_) => (&[][..], Err("the parser panics".into())),
        };
        let Err(reason) = result else {
            same.fetch_add(1, Relaxed);
            pictures.fetch_add(made.map_or(0, |stream| stream.pictures as u64), Relaxed);
            return;
        };
        different.fetch_add(1, Relaxed);
        let settings = made.as_ref().map_or("", |stream| &stream.settings);
        println!("seed {seed}: {reason}\n{settings}\n");
        let file = folder.join(format!("{seed}.hevc"));
        if let Err(e) = fs::create_dir_all(folder).and_then(|()| fs::write(file, data)) {
            println!("the stream cannot be written: {e}");
        }
    };
    let threads = thread::available_parallelism()?.get();
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some(seed) =
                    Some(next.fetch_add(1, Relaxed)).filter(|s| *s < from + count)
                {
                    run(seed);
                }
            });
        }
    });
    fs::remove_dir_all(&work)?;
    let [same, pictures, empty, different] =
        [same, pictures, empty, different].map(AtomicU64::into_inner);
    println!("{same} streams, {pictures} pictures: the samples of the reference software");
    println!("{different} streams differ, {empty} seeds give no stream");
    // Nothing compared is not a success.
    Ok(if different == 0 && same * 2 > count {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Whether every way to decode `stream` gives the samples of the reference software.
fn compare(stream: &Stream, hm: &Path, work: &Path, seed: u64) -> Result<(), String> {
    let data = &stream.data;
    let run = |threads| -> Result<Vec<Frame>, String> {
        panic::catch_unwind(|| {
            let frames = decode(data, threads)?;
            let photo = stream.pictures == 1 && frames.len() == 1;
            if photo && alone(data, threads)? != frames[0] {
                return Err("a picture alone has other samples than in a sequence".to_string());
            }
            Ok(frames)
        })
        .unwrap_or_else(|_| Err("panic".into()))
    };
    let frames = run(1)?;
    if run(4)? != frames {
        return Err("4 threads give other samples than 1".into());
    }
    if stream.planes.is_empty() && samples(&frames) != reference(data, hm, work, seed)? {
        return Err("other samples than the reference software".into());
    }
    // It does not read colour planes coded apart: it gets each as a monochrome stream.
    for (id, plane) in stream.planes.iter().enumerate() {
        let frames: Vec<Frame> = frames.iter().map(|frame| alone_plane(frame, id)).collect();
        if samples(&frames) != reference(plane, hm, work, seed)? {
            return Err(format!(
                "other samples than the reference software in plane {id}"
            ));
        }
    }
    Ok(())
}

/// A plane of `frame` as a monochrome picture.
fn alone_plane(frame: &Frame, id: usize) -> Frame {
    let mut plane = Frame {
        chroma_format: 0,
        ..frame.clone()
    };
    plane.planes = [frame.planes[id].clone(), Vec::new(), Vec::new()];
    plane
}

fn decode(data: &[u8], threads: usize) -> Result<Vec<Frame>, String> {
    let mut decoder = SequenceDecoder::new(DecodeOptions::new().with_max_threads(threads));
    let mut frames = Vec::new();
    let units = access_units(data);
    for (i, unit) in units.iter().enumerate() {
        // Several pictures at once, when there are threads for them.
        while let Some(next) = units.get(i + decoder.pictures_ahead()) {
            if !decoder.decode_ahead(next) {
                break;
            }
        }
        frames.extend(
            decoder
                .decode_in_display_order(unit)
                .map_err(|e| e.to_string())?,
        );
    }
    frames.extend(decoder.flush());
    Ok(frames)
}

/// The only picture, decoded as those of HEIC files: with samples of 8 bits when that is enough.
fn alone(data: &[u8], threads: usize) -> Result<Frame, String> {
    let options = DecodeOptions::new().with_max_threads(threads);
    let mut workspace = DecodeWorkspace::default();
    let (view, _) =
        decode_picture_view_into(data, options, &mut workspace).map_err(|e| e.to_string())?;
    match view {
        DecodedFrameView::U8(frame, crop) => Ok(frame.to_frame_cropped(crop)),
        _ => decode_picture(data, options).map_err(|e| e.to_string()),
    }
}

/// The samples as the reference software writes them: 16 bits as soon as a plane has more than 8.
fn samples(frames: &[Frame]) -> Vec<u8> {
    let mut out = Vec::new();
    for frame in frames {
        let planes = if frame.chroma_format == 0 { 1 } else { 3 };
        let two_bytes = frame.bit_depth.iter().any(|&bits| bits > 8);
        for &sample in frame.planes[..planes].iter().flatten() {
            let bytes = sample.to_le_bytes();
            out.extend(&bytes[..if two_bytes { 2 } else { 1 }]);
        }
    }
    out
}

fn reference(data: &[u8], hm: &Path, work: &Path, seed: u64) -> Result<Vec<u8>, String> {
    let [input, output] = ["hevc", "yuv"].map(|kind| work.join(format!("{seed}.{kind}")));
    let run = || {
        fs::write(&input, data)?;
        let mut command = Command::new(hm);
        command.arg("-b").arg(&input).arg("-o").arg(&output);
        let done = command.args(["-d", "0"]).output()?;
        let samples = fs::read(&output).unwrap_or_default();
        Ok::<_, std::io::Error>((done, samples))
    };
    let result = run();
    let _ = (fs::remove_file(&input), fs::remove_file(&output));
    let (done, samples) =
        result.map_err(|e| format!("the reference software does not run: {e}"))?;
    if done.status.success() {
        return Ok(samples);
    }
    let text = [done.stdout, done.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    let last = text.lines().rfind(|line| !line.trim().is_empty());
    Err(format!(
        "the reference software fails: {}",
        last.unwrap_or("")
    ))
}
