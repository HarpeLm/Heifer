//! `x86-bench check THREADS files...` compares the pixels of heifer-av1-dec and dav1d.
//! `x86-bench time THREADS MS files...` times both in turn for MS milliseconds per file.
//! Files are IVF. A ratio under 1 means that heifer is faster.
use heifer_av1_dec::{Decoder, FrameParser, SamplePlanes};
use std::time::Instant;

unsafe extern "C" {
    fn dv_run(
        threads: i32,
        delay: i32,
        tu: *const *const u8,
        size: *const usize,
        n: i32,
        h: *mut u64,
    ) -> i32;
    fn cpu_ms() -> f64;
}

const SEED: u64 = 0xcbf2_9ce4_8422_2325;

/// The temporal units of an IVF file.
fn units(b: &[u8]) -> Vec<&[u8]> {
    let (mut p, mut v) = (32, vec![]);
    while p + 12 <= b.len() {
        let n = u32::from_le_bytes(b[p..p + 4].try_into().unwrap()) as usize;
        v.push(&b[p + 12..p + 12 + n]);
        p += 12 + n;
    }
    v
}

fn hash(h: &mut u64, bytes: impl Iterator<Item = u8>) {
    for x in bytes {
        *h = (*h ^ u64::from(x)).wrapping_mul(0x100_0000_01b3);
    }
}

fn heifer(tus: &[&[u8]], threads: usize, mut h: Option<&mut u64>) -> usize {
    let mut decoder = Decoder::new().with_threads(threads);
    let mut parser = FrameParser::from_config(&[]).unwrap();
    let mut pictures = 0;
    for tu in tus {
        for frame in parser.parse(tu).unwrap() {
            let Some(picture) = decoder.decode_native(&frame).unwrap() else {
                continue;
            };
            pictures += 1;
            if let Some(h) = h.as_deref_mut() {
                match &picture.planes {
                    SamplePlanes::U8(v) => v.iter().for_each(|p| hash(h, p.iter().copied())),
                    SamplePlanes::U16(v) => v
                        .iter()
                        .for_each(|p| hash(h, p.iter().flat_map(|x| x.to_le_bytes()))),
                }
            }
            std::hint::black_box(&picture);
        }
    }
    pictures
}

fn dav1d(tus: &[&[u8]], threads: usize, h: Option<&mut u64>) -> usize {
    let data: Vec<_> = tus.iter().map(|x| x.as_ptr()).collect();
    let size: Vec<_> = tus.iter().map(|x| x.len()).collect();
    // One picture at a time for stills; dav1d's own choice for sequences.
    let delay = i32::from(tus.len() == 1);
    let h = h.map_or(std::ptr::null_mut(), |h| h as *mut u64);
    // SAFETY: the arrays hold `tus.len()` entries that outlive the call.
    let n = unsafe {
        dv_run(
            threads as i32,
            delay,
            data.as_ptr(),
            size.as_ptr(),
            tus.len() as i32,
            h,
        )
    };
    assert!(n > 0, "dav1d: {n}");
    n as usize
}

/// Wall and processor time in milliseconds.
fn time(f: impl FnOnce()) -> (f64, f64) {
    // SAFETY: no arguments, no state.
    let (cpu, wall) = (unsafe { cpu_ms() }, Instant::now());
    f();
    let wall = wall.elapsed().as_secs_f64() * 1e3;
    (wall, unsafe { cpu_ms() } - cpu)
}

fn best_and_median(runs: &[(f64, f64)]) -> (f64, f64) {
    let mut v: Vec<f64> = runs.iter().map(|r| r.0).collect();
    v.sort_by(f64::total_cmp);
    (v[0], v[v.len() / 2])
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let threads: usize = args[1].parse().unwrap();
    let name = |f: &str| {
        f.rsplit('/')
            .next()
            .unwrap()
            .trim_end_matches(".ivf")
            .to_owned()
    };
    if args[0] == "check" {
        let mut bad = 0;
        for f in &args[2..] {
            let bytes = std::fs::read(f).unwrap();
            let tus = units(&bytes);
            let (mut a, mut b) = (SEED, SEED);
            let same =
                heifer(&tus, threads, Some(&mut a)) == dav1d(&tus, threads, Some(&mut b)) && a == b;
            if !same {
                bad += 1;
                println!("DIFFERENT {}", name(f));
            }
        }
        println!(
            "{} threads: {} files, {bad} different",
            threads,
            args.len() - 2
        );
        std::process::exit(i32::from(bad > 0));
    }
    let budget: f64 = args[2].parse().unwrap();
    println!(
        "| {:22} | runs | heifer ms | dav1d ms | best h/d | median h/d | CPU h/d |",
        "stream"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|");
    let mut sums = [0.0; 3];
    for f in &args[3..] {
        let bytes = std::fs::read(f).unwrap();
        let tus = units(&bytes);
        let (mut h, mut d) = (vec![], vec![]);
        let start = Instant::now();
        while start.elapsed().as_secs_f64() * 1e3 < budget || h.len() < 5 {
            // Each goes first every other time.
            for k in 0..2 {
                if (h.len().min(d.len()) + k) % 2 == 0 {
                    h.push(time(|| assert!(heifer(&tus, threads, None) > 0)));
                } else {
                    d.push(time(|| assert!(dav1d(&tus, threads, None) > 0)));
                }
            }
        }
        let (a, b) = (best_and_median(&h), best_and_median(&d));
        let cpu = |v: &[(f64, f64)]| v.iter().map(|r| r.1).sum::<f64>() / v.len() as f64;
        let ratios = [a.0 / b.0, a.1 / b.1, cpu(&h) / cpu(&d)];
        for (s, r) in sums.iter_mut().zip(ratios) {
            *s += r.ln();
        }
        println!(
            "| {:22} | {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} |",
            name(f),
            h.len(),
            a.0,
            b.0,
            ratios[0],
            ratios[1],
            ratios[2]
        );
    }
    let g = sums.map(|s| (s / (args.len() - 3) as f64).exp());
    println!(
        "| **geometric mean** | | | | **{:.3}** | **{:.3}** | **{:.3}** |",
        g[0], g[1], g[2]
    );
}
