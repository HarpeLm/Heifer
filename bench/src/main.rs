//! bench windows|heifer FILE THREADS RUNS [LIMIT_MIB [LIMIT_MPX]]: milliseconds from the file on disk to sRGB pixels, 8 bits, turned.
//! bench same FILE: how far apart the pixels of both are.
//! bench idle FILE: reads nothing (memory of the program alone).
use std::{path::Path, time::Instant};

type Pixels = (u32, u32, Vec<u8>);

/// Glint's `shell::decoded` (crates/glint-core/src/shell/imp/pictures.rs at 64ad357a), as it is there.
fn by_windows(path: &Path) -> windows::core::Result<Pixels> {
    use windows::Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat, BitmapTransform,
        ColorManagementMode, ExifOrientationMode,
    };
    use windows::Storage::{FileAccessMode, StorageFile};
    let file = StorageFile::GetFileFromPathAsync(&windows::core::HSTRING::from(path.as_os_str()))?.join()?;
    let stream = file.OpenAsync(FileAccessMode::Read)?.join()?;
    let decoder = BitmapDecoder::CreateAsync(&stream)?.join()?;
    let (across, down) = (decoder.PixelWidth()?, decoder.PixelHeight()?);
    let transform = BitmapTransform::new()?;
    transform.SetScaledWidth(across)?;
    transform.SetScaledHeight(down)?;
    transform.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
    let pixels = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Straight,
            &transform,
            ExifOrientationMode::RespectExifOrientation,
            ColorManagementMode::ColorManageToSRgb,
        )?
        .join()?;
    let turned = decoder.OrientedPixelWidth()? != across;
    let (width, height) = if turned { (down, across) } else { (across, down) };
    let mut data = pixels.DetachPixelData()?.to_vec();
    // The preview swaps them to RGBA too (picture/decode.rs, `by_codecs`).
    for [blue, _, red, _] in data.as_chunks_mut::<4>().0 {
        std::mem::swap(blue, red);
    }
    Ok((width, height, data))
}

fn by_heifer(path: &Path, threads: usize, (limit_mib, limit_mpx): (u64, u64)) -> Result<Pixels, heifer::Error> {
    let bytes = std::fs::read(path).expect("the file");
    let options = heifer::Options::new()
        .with_max_threads(threads)
        .with_max_pixels(limit_mpx << 20)
        .with_max_memory_bytes(limit_mib << 20);
    let image = heifer::decode_srgb_rgba8(&bytes, &options)?;
    Ok((image.width, image.height, image.data))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = std::fs::canonicalize(&args[1]).expect("the file");
    // Windows.Storage takes no \\?\ path.
    let path = path.to_string_lossy().trim_start_matches(r"\\?\").to_string();
    let path = Path::new(&path);
    let number = |at: usize, other: u64| args.get(at).map_or(other, |text| text.parse().expect("a number"));
    let threads = number(2, 0) as usize;
    let limit = (number(4, 512), number(5, 0));
    match args[0].as_str() {
        "idle" => println!("idle"),
        "same" => match (by_windows(path), by_heifer(path, 0, limit)) {
            (Ok(a), Ok(b)) if (a.0, a.1) == (b.0, b.1) => {
                let apart = a.2.iter().zip(&b.2).map(|(a, b)| u64::from(a.abs_diff(*b)));
                let most = apart.clone().max().unwrap_or(0);
                println!("{}x{} mean {:.3} most {most}", a.0, a.1, apart.sum::<u64>() as f64 / a.2.len() as f64);
            }
            (a, b) => println!("windows {:?} heifer {:?}", a.map(|a| (a.0, a.1)), b.map(|b| (b.0, b.1))),
        },
        who => {
            let mut times = Vec::new();
            for _ in 0..number(3, 1) {
                let start = Instant::now();
                let done = if who == "windows" {
                    by_windows(path).map(|p| (p.0, p.1)).map_err(|e| e.to_string())
                } else {
                    by_heifer(path, threads, limit).map(|p| (p.0, p.1)).map_err(|e| e.to_string())
                };
                match done {
                    Ok(_) => times.push(start.elapsed().as_secs_f64() * 1e3),
                    Err(error) => return println!("refused after {:.1} ms: {error}", start.elapsed().as_secs_f64() * 1e3),
                }
            }
            let first = times[0];
            times.sort_by(f64::total_cmp);
            println!("first {first:.0} median {:.0}", times[times.len() / 2]);
        }
    }
}
