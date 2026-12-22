//! Measures heifer and other HEIC decoders and encoders; driven by `run.py`.
//!
//! heifer-benchmarks decode <file.heic> <threads> <out_dir> [decoder,...]   (with RAYON_NUM_THREADS=<threads>)
//! heifer-benchmarks encode <image.png> <out_dir>
//! heifer-benchmarks webp-encode <image.png> <out_dir> <lossy|lossless>
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Instant;

type Decoder = Box<dyn Fn(&[u8]) -> Result<(u32, u32, Vec<u8>), String>>;

fn rgb_to_rgba(rgb: &[u8]) -> Vec<u8> {
    rgb.chunks_exact(3)
        .flat_map(|p| [p[0], p[1], p[2], 255])
        .collect()
}

/// Median of a slice of times (empty slice gives 0).
fn median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    s[s.len() / 2]
}

/// Smallest of a slice of times.
fn best(v: &[f64]) -> f64 {
    v.iter().fold(f64::MAX, |m, &x| m.min(x))
}

/// Decoders of other formats than HEIC: selected by name from run.py, never in the default run.
const NOT_HEIC: [&str; 3] = ["imgalifier-avif", "heifer-webp", "heifer-webp-animation"];

fn decoders(threads: usize) -> Vec<(&'static str, Decoder)> {
    let zune = |hw: bool| -> Decoder {
        Box::new(move |data: &[u8]| {
            use zune_heic::zune_core::bytestream::ZCursor;
            use zune_heic::zune_core::options::DecoderOptions;
            let o = DecoderOptions::default()
                .set_max_width(1 << 16)
                .set_max_height(1 << 16)
                .set_num_threads(threads as u8)
                .hvec_set_use_videotoolbox(hw);
            let mut d = zune_heic::HeifDecoder::new_with_options(ZCursor::new(data), o);
            let px = d.decode().map_err(|e| format!("{e:?}"))?;
            let (w, h) = (d.width().ok_or("no width")?, d.height().ok_or("no height")?);
            let px = if px.len() == w * h * 3 {
                rgb_to_rgba(&px)
            } else {
                px
            };
            Ok((w as u32, h as u32, px))
        })
    };
    vec![
        (
            "heifer",
            Box::new(move |data: &[u8]| {
                let o = heifer::Options::new()
                    .with_max_threads(threads)
                    .with_max_pixels(1 << 30);
                let img = heifer::decode_with_options(data, &o).map_err(|e| e.to_string())?;
                Ok((img.width, img.height, img.to_rgba8()))
            }),
        ),
        (
            "heifer8",
            Box::new(move |data: &[u8]| {
                let o = heifer::Options::new()
                    .with_max_threads(threads)
                    .with_max_pixels(1 << 30);
                let img = heifer::decode_rgba8(data, &o).map_err(|e| e.to_string())?;
                Ok((img.width, img.height, img.data))
            }),
        ),
        (
            "heic-rs",
            Box::new(|data: &[u8]| {
                let o = heic_rs::DecodeOptions {
                    layout: heic_rs::PixelLayout::Rgba8,
                    ..Default::default()
                };
                let img = heic_rs::decode(data, &o).map_err(|e| e.to_string())?;
                Ok((img.width, img.height, img.data))
            }),
        ),
        (
            "heic",
            Box::new(|data: &[u8]| {
                let out = heic::DecoderConfig::new()
                    .decode(data, heic::PixelLayout::Rgba8)
                    .map_err(|e| format!("{e:?}"))?;
                Ok((out.width, out.height, out.data))
            }),
        ),
        (
            "heic-decoder",
            Box::new(|data: &[u8]| {
                let img = heic_decoder::decode(data).map_err(|e| e.to_string())?;
                let rgb = img.to_rgb8().map_err(|e| e.to_string())?;
                Ok((img.width as u32, img.height as u32, rgb_to_rgba(&rgb.data)))
            }),
        ),
        (
            "heif-oxide",
            Box::new(|data: &[u8]| {
                // Always uses every core (`available_parallelism`): no thread setting.
                let mut limits = heif_oxide::Limits::default();
                limits.max_pixels = 1 << 30;
                let img =
                    heif_oxide::decode_bytes_with(data, &limits).map_err(|e| e.to_string())?;
                Ok((img.width, img.height, img.to_rgba8()))
            }),
        ),
        ("zune-heic", zune(false)),
        ("zune-heic+hw", zune(true)),
        (
            "imgalifier-heif",
            Box::new(move |data: &[u8]| {
                let mut limits = imgalifier_heif::Limits::default();
                limits.max_threads = threads;
                limits.max_pixels = 1 << 30;
                let backend = imgalifier_heif::hevc::HevcBackend::default();
                let img = imgalifier_heif::Decoder::new(data, backend, limits)
                    .and_then(|d| d.decode_primary())
                    .map_err(|e| e.to_string())?;
                Ok((img.width, img.height, img.data))
            }),
        ),
        (
            "imgalifier-avif",
            Box::new(move |data: &[u8]| {
                let mut limits = imgalifier_avif::Limits::default();
                limits.max_threads = threads;
                limits.max_pixels = 1 << 30;
                let backend = imgalifier_avif::Av1Backend {
                    threads: threads as u32,
                    ..Default::default()
                };
                let img = imgalifier_avif::Decoder::new(data, backend, limits)
                    .and_then(|d| d.decode_primary())
                    .map_err(|e| e.to_string())?;
                Ok((img.width, img.height, img.data))
            }),
        ),
        (
            "heifer-webp",
            Box::new(move |data: &[u8]| {
                let img = heifer_webp_dec::decode_with_threads(data, 1 << 30, threads)
                    .map_err(|e| e.to_string())?;
                Ok((img.width, img.height, img.rgba))
            }),
        ),
        // Every frame, composed: gives the last one.
        (
            "heifer-webp-animation",
            Box::new(move |data: &[u8]| {
                let file =
                    heifer_webp_dec::container::WebpFile::parse(data).map_err(|e| e.to_string())?;
                let control = heifer::DecodeControl::new();
                let frames = heifer_webp_dec::animation::frames(&file, 1 << 30, threads, &control)
                    .map_err(|e| e.to_string())?;
                let mut last = Vec::new();
                for frame in frames {
                    last = frame.map_err(|e| e.to_string())?.rgba;
                }
                Ok((file.width, file.height, last))
            }),
        ),
    ]
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a[1].as_str() {
        "decode" => {
            let data = std::fs::read(&a[2]).unwrap();
            let threads: usize = a[3].parse().unwrap();
            let out = std::path::Path::new(&a[4]);
            std::fs::create_dir_all(out).unwrap();
            // Optional comma-separated decoder names; by default every HEIC decoder.
            let only: Option<Vec<&str>> = a.get(5).map(|l| l.split(',').collect());
            for (name, dec) in decoders(threads) {
                let wanted = match &only {
                    Some(names) => names.contains(&name),
                    None => !NOT_HEIC.contains(&name),
                };
                if !wanted {
                    continue;
                }
                let mut times = Vec::new();
                let mut result = None;
                for _ in 0..5 {
                    let t = Instant::now();
                    let r = catch_unwind(AssertUnwindSafe(|| dec(&data)));
                    times.push(t.elapsed().as_secs_f64() * 1000.0);
                    match r {
                        Ok(Ok(img)) => result = Some(img),
                        Ok(Err(e)) => {
                            println!("{name}\tERR\t{e}");
                            break;
                        }
                        Err(_) => {
                            println!("{name}\tPANIC");
                            break;
                        }
                    }
                }
                if let Some((w, h, px)) = result {
                    times.sort_by(f64::total_cmp);
                    std::fs::write(out.join(format!("{name}.rgba")), &px).unwrap();
                    println!("{name}\t{:.1}\t{w}x{h}", times[times.len() / 2]);
                }
            }
        }
        "encode" => {
            let img = image::open(&a[2]).unwrap().to_rgb8();
            let (w, h) = img.dimensions();
            let out = std::path::Path::new(&a[3]);
            std::fs::create_dir_all(out).unwrap();
            for q in [40u8, 55, 70, 82, 90] {
                let t = Instant::now();
                let o = heifer::EncodeOptions::new()
                    .with_quality(q)
                    .with_max_threads(0);
                let heic = heifer::encode_rgb8(w, h, img.as_raw(), &o).unwrap();
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                let t1 = Instant::now();
                let o1 = heifer::EncodeOptions::new()
                    .with_quality(q)
                    .with_max_threads(1);
                heifer::encode_rgb8(w, h, img.as_raw(), &o1).unwrap();
                let ms1 = t1.elapsed().as_secs_f64() * 1000.0;
                let p = out.join(format!("heifer_q{q}.heic"));
                std::fs::write(&p, &heic).unwrap();
                println!(
                    "heifer\tq{q}\t{}\t{ms:.0}\t{ms1:.0}\t{}",
                    heic.len(),
                    p.display()
                );
            }
            for (ename, effort, subsample) in [
                ("still265-fast", still265::Effort::Fast, true),
                ("still265-slow", still265::Effort::Slow, true),
                ("still265-slow-444", still265::Effort::Slow, false),
            ] {
                for qp in [21u8, 25, 29, 33, 38] {
                    let t = Instant::now();
                    let mut image = still265::Image::from_rgb8(
                        img.as_raw(),
                        w,
                        h,
                        still265::ColorSpace::YCbCr,
                        false,
                        8,
                    );
                    if subsample {
                        image.subsample_to_420(1); // 4:2:0, like heifer, Apple and iPhone photos
                    }
                    let enc = still265::RustStillHevcEncoder::new(effort);
                    let r = catch_unwind(AssertUnwindSafe(|| {
                        still265::encode_heic(
                            image,
                            &enc,
                            qp,
                            still265::HeicEncodeOptions::default(),
                        )
                    }));
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    match r {
                        Ok(Ok(heic)) => {
                            let p = out.join(format!("{ename}_qp{qp}.heic"));
                            std::fs::write(&p, &heic).unwrap();
                            println!(
                                "{ename}\tqp{qp}\t{}\t{ms:.0}\t-\t{}",
                                heic.len(),
                                p.display()
                            );
                        }
                        Ok(Err(e)) => println!("{ename}\tqp{qp}\tERR {e:?}"),
                        Err(_) => println!("{ename}\tqp{qp}\tPANIC"),
                    }
                }
            }
        }
        "webp-encode" => {
            use heifer_webp_enc::{Config, SpeedPreset, encode};
            let img = image::open(&a[2]).unwrap().to_rgba8();
            let (w, h) = img.dimensions();
            let out = std::path::Path::new(&a[3]);
            std::fs::create_dir_all(out).unwrap();
            let lossless = a[4] == "lossless";
            let qualities: &[u8] = if lossless {
                &[100]
            } else {
                &[40, 60, 75, 85, 95]
            };
            for (speed_name, speed) in [
                ("fast", SpeedPreset::Fast),
                ("medium", SpeedPreset::Medium),
                ("slow", SpeedPreset::Slow),
            ] {
                for &q in qualities {
                    let config = Config::default()
                        .with_lossless(lossless)
                        .with_quality(f32::from(q))
                        .with_speed(speed);
                    // On every core, then on one.
                    let mut file = Vec::new();
                    let [all, one] = [0, 1].map(|threads| {
                        let config = config.with_threads(threads);
                        let mut times = [0.0; 3];
                        for time in &mut times {
                            let t = Instant::now();
                            file = encode(w, h, img.as_raw(), &config).unwrap();
                            *time = t.elapsed().as_secs_f64() * 1000.0;
                        }
                        median(&times)
                    });
                    let p = out.join(format!("heifer-{speed_name}_q{q}.webp"));
                    std::fs::write(&p, &file).unwrap();
                    println!(
                        "heifer-{speed_name}\t{q}\t{}\t{all:.1}\t{one:.1}\t{}",
                        file.len(),
                        p.display()
                    );
                }
            }
        }
        // Profiles one decoder in a loop (best-of-N), for sampling profilers and stable
        // timings. `heifer-benchmarks profile <decoder> <file> <iters>`. For a single-threaded
        // competitor set RAYON_NUM_THREADS=1 in the environment. Not used by run.py.
        "profile" => {
            let data = std::fs::read(&a[3]).unwrap();
            let iters: usize = a[4].parse().unwrap();
            let dec = decoders(1)
                .into_iter()
                .find(|(name, _)| *name == a[2])
                .unwrap_or_else(|| panic!("unknown decoder {}", a[2]))
                .1;
            let mut best = f64::MAX;
            let mut total = 0.0;
            for _ in 0..iters {
                let t = Instant::now();
                let img = dec(&data).unwrap();
                std::hint::black_box(img);
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                best = best.min(ms);
                total += ms;
            }
            println!(
                "{}\t{}\tbest {best:.1} ms\tmean {:.1} ms over {iters} iters",
                a[2],
                a[3],
                total / iters as f64
            );
        }
        "ab" => {
            // Intra-process interleaved A/B: alternates the two decoders every iteration and
            // flips their order every other pair, so drift and contention hit both equally.
            let data = std::fs::read(&a[4]).unwrap();
            let iters: usize = a[5].parse().unwrap();
            let all = decoders(1);
            let find = |name: &str| -> &Decoder {
                &all.iter()
                    .find(|(n, _)| *n == name)
                    .unwrap_or_else(|| panic!("unknown decoder {name}"))
                    .1
            };
            let (da, db) = (find(&a[2]), find(&a[3]));
            let mut ta = Vec::with_capacity(iters);
            let mut tb = Vec::with_capacity(iters);
            for i in 0..iters {
                let run = |d: &Decoder, t: &mut Vec<f64>| {
                    let start = Instant::now();
                    let img = d(&data).unwrap();
                    std::hint::black_box(img);
                    t.push(start.elapsed().as_secs_f64() * 1000.0);
                };
                if i % 2 == 1 {
                    run(db, &mut tb);
                    run(da, &mut ta);
                } else {
                    run(da, &mut ta);
                    run(db, &mut tb);
                }
            }
            let ratio: Vec<f64> = ta.iter().zip(&tb).map(|(a, b)| a / b).collect();
            let mut rs = ratio.clone();
            rs.sort_by(f64::total_cmp);
            println!(
                "{}\t{}\t{}\tbest {:.1}\t{:.1}\tmedian {:.1}\t{:.1}\tratio(min) {:.3}\tratio(med) {:.3}",
                a[2],
                a[3],
                a[4],
                best(&ta),
                best(&tb),
                median(&ta),
                median(&tb),
                best(&ta) / best(&tb),
                rs[rs.len() / 2],
            );
        }
        "sequence" => {
            // Benchmarks sequence encoding & decoding on panning textured motion across presets
            // and B-frame configurations: `heifer-benchmarks sequence [frames] [w] [h] [out_dir]`.
            let n: usize = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(45);
            let w: u32 = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(192);
            let h: u32 = a.get(4).and_then(|s| s.parse().ok()).unwrap_or(128);
            let out_dir = a.get(5).map(std::path::PathBuf::from);
            if let Some(dir) = &out_dir {
                std::fs::create_dir_all(dir).unwrap();
            }
            let frames: Vec<heifer::Image> = (0..n)
                .map(|t| {
                    let mut img = heifer::Image::filled(w, h, 8, [0, 0, 0, 255]);
                    for (i, p) in img.data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let (x, y) = (i as u32 % w, i as u32 / w);
                        let sx = x as f64 + 1.5 * t as f64;
                        let sy = y as f64 + 0.5 * t as f64;
                        let blob = 70.0
                            * (-((f64::from(x) - f64::from(w) * 0.35 - 1.5 * t as f64).powi(2)
                                + (f64::from(y) - f64::from(h) * 0.40 - 0.5 * t as f64).powi(2))
                                / 280.0)
                                .exp();
                        let bg = 120.0
                            + 55.0 * (sx * 0.13).sin()
                            + 45.0 * (sy * 0.17).cos()
                            + 20.0 * ((sx + sy) * 0.29).sin();
                        let luma = (bg + blob).round().clamp(0.0, 255.0) as u16;
                        p[..3].copy_from_slice(&[luma, (255 - luma / 2), (luma / 2 + 50).min(255)]);
                    }
                    img
                })
                .collect();
            let durations = vec![1.0 / 30.0; n];
            let cases = [
                ("p-only", 0usize, heifer::EncodeSpeed::Medium),
                ("b2-fast", 2, heifer::EncodeSpeed::Fast),
                ("b2-medium", 2, heifer::EncodeSpeed::Medium),
                ("b2-slow", 2, heifer::EncodeSpeed::Slow),
                ("b3-hier", 3, heifer::EncodeSpeed::Medium),
            ];
            for (name, b_frames, speed) in cases {
                let opts = heifer::EncodeOptions::new()
                    .with_quality(78)
                    .with_b_frames(b_frames)
                    .with_speed(speed);
                let t_enc = Instant::now();
                let bytes = heifer::encode_sequence(&frames, &durations, &opts).unwrap();
                let enc_ms = t_enc.elapsed().as_secs_f64() * 1000.0;
                if let Some(dir) = &out_dir {
                    std::fs::write(dir.join(format!("{name}.heics")), &bytes).unwrap();
                }
                let t_dec = Instant::now();
                let dec: Vec<heifer::Image> = heifer::decode_sequence(&bytes)
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                let dec_ms = t_dec.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(dec.len(), n);
                let mse: f64 = frames
                    .iter()
                    .zip(&dec)
                    .flat_map(|(o, d)| o.data.iter().zip(&d.data))
                    .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
                    .sum::<f64>()
                    / (n as f64 * f64::from(w * h) * 4.0);
                let psnr = 10.0 * (255.0_f64.powi(2) / mse.max(1e-9)).log10();
                println!(
                    "{name}\t{}x{}_x{n}\t{} B\tenc {enc_ms:.0} ms ({:.1} fps)\tdec {dec_ms:.1} ms\t{psnr:.2} dB",
                    w,
                    h,
                    bytes.len(),
                    n as f64 / (enc_ms / 1000.0)
                );
            }
        }
        "av1-yuv" => {
            // Raw AV1 IVF -> native YUV decode (no container, no RGBA conversion), directly comparable to dav1d.
            let ivf = std::fs::read(&a[2]).unwrap();
            assert!(ivf.starts_with(b"DKIF"), "expected IVF file");
            let threads: usize = a[3].parse().unwrap();
            let iters: usize = a.get(4).map_or(15, |s| s.parse().unwrap());
            let mut obus = Vec::new();
            let mut pos = 32;
            while pos + 12 <= ivf.len() {
                let sz = u32::from_le_bytes(ivf[pos..pos + 4].try_into().unwrap()) as usize;
                pos += 12;
                obus.push(&ivf[pos..pos + sz]);
                pos += sz;
            }
            let run_once = || {
                let mut dec = heifer_av1_dec::Decoder::new().with_threads(threads);
                for &pkt in &obus {
                    for f in heifer_av1_dec::frames(pkt, &[]).unwrap() {
                        let pic = dec.decode_native(&f).unwrap();
                        std::hint::black_box(pic);
                    }
                }
            };
            for _ in 0..2 {
                run_once();
            }
            let mut times = Vec::with_capacity(iters);
            for _ in 0..iters {
                let t = Instant::now();
                run_once();
                times.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            println!(
                "heifer-av1-dec\t{}\t{threads}T\tbest {:.1} ms\tmedian {:.1} ms over {iters} iters",
                a[2],
                best(&times),
                median(&times)
            );
        }
        _ => panic!("decode|encode|webp-encode|profile|ab|sequence|av1-yuv"),
    }
}
