//! `heifer`: converts HEIC/HEIF photos to and from PNG, JPEG, WebP and other formats.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use heifer::image_crate::HeifEncoder;
use heifer::{
    EncodeCodec, EncodeFormat, EncodeOptions, EncodeSpeed, MetadataAction, MetadataPatch, Options,
    Region, ToneMapCurve,
};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::metadata::Orientation;
use image::{
    DynamicImage, ImageBuffer, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Luma, Rgba,
};

mod json;
mod p3_profile;

const USAGE: &str = "\
heifer: convert HEIC/HEIF photos, in pure Rust

Usage:
  heifer <input> <output> [-q <quality>]        convert one file
  heifer <frames>... <out.heics|out.avis|out.webp> [--fps <n>]
                                                 encode images as a HEIF/AVIF sequence or an
                                                 animated WebP
  heifer <inputs>... --to <format> [-o <dir>] [-q <quality>]
                                                 convert files, patterns, or folders
  heifer remux <input> <output> [strip flags]    losslessly strip/edit metadata without re-encoding
  heifer info [--json] <files>...                show size and metadata

The formats come from the file extensions: heic (or heif, heics), avif (or avis), png, jpg, webp,
tiff, bmp, gif. A folder gives its HEIC, AVIF and WebP files.
EXIF and ICC profiles are kept, and photos are written upright.

Options:
  -q, --quality <0-100>       quality of HEIC, AVIF, JPEG and WebP output (default: 80, 90 for
                              JPEG, lossless for WebP)
      --format <mode>         HEIC/AVIF coding: 420 (default), 422, 444 or lossless; WebP has 420
                              and lossless
      --lossless              same as --format lossless
      --bit-depth <n>         bits per sample of HEIC (8 or 10) and AVIF (8, 10 or 12) output
                              (default: as the input, up to 10 for HEIC)
      --speed <preset>        HEIC/AVIF/WebP speed preset: fastest (HEIC images), fast, medium
                              (default), thorough or slow
      --sharp-yuv             sharper edges between vivid colours in WebP with -q
      --near-lossless <0-100> smaller lossless WebP images: 100 is exact, and each 20 less about
                              doubles the differences allowed
      --keyframe-interval <n> max frames between keyframes in .heics sequences (default: 30)
      --b-frames <n>          max consecutive B-frames in .heics sequences (default: 0): smaller
                              files, which macOS does not show
      --fps <n>               frame rate for sequences from still images (default: 25)
  -s, --max-size <size>       HEIC/AVIF no larger than this (e.g. 500K, 2M): chooses quality
      --aux                   also write every auxiliary image as PNG
      --depth                 also write the depth map as PNG
      --json                  with `info`, print a JSON array (one object per file)
      --gain-map              also write the HDR gain map as PNG
      --frames                write every frame of an image sequence (burst, animation) instead
                              of the main image: out.png gives out-001.png, out-002.png, ...;
                              out.gif, out.apng or out.webp gives one animated file, and
                              out.webp takes an animated GIF or PNG too
                              A .heics or .avis output writes an animated GIF, APNG, sequence or
                              multiple input images as an image sequence
      --frame <index>         extract a single 0-based frame from a .heics/.avis sequence or an
                              animated WebP
      --region <x,y,w,h>      decode only a rectangular region (ROI) from HEIF/AVIF grids; with
                              --frames, crop every image
      --color-space <space>   output color space for HEIC/AVIF/WebP/TIFF decode: srgb or display-p3
      --partial               convert truncated or damaged HEIC and AVIF photos too, with black
                              in place of the tiles that are lost
      --tone-map <curve>      HDR tone mapping curve: soft, reinhard, aces or hable
      --strip-gps             remove GPS EXIF tags (losslessly in `remux`, or when converting)
      --strip-exif            remove all EXIF metadata
      --strip-xmp             remove XMP metadata (in `remux`)
      --strip-iptc            remove IPTC metadata (in `remux`)
  -t, --to <format>           output format when converting several files
  -o, --out-dir <dir>         output folder (default: next to each input)
  -f, --force                 overwrite existing files
  -h, --help                  show this help
  -V, --version               show the version

Auxiliary images are written next to the output, for example photo.depth.png.

Examples:
  heifer IMG_1234.heic photo.jpg
  heifer IMG_1234.heic photo.jpg --depth
  heifer portrait.heic portrait.png --aux
  heifer *.HEIC --to jpg -o converted --gain-map
  heifer photos --to jpg -o converted
  heifer burst.heics frames.png --frames
  heifer burst.heics burst.gif --frames
  heifer animation.webp animation.heics
  heifer animation.gif animation.webp --frames -q 75
  heifer frame_*.png burst.heics --fps 30 --speed fast
  heifer animation.gif animation.heics -q 70 --b-frames 3
  heifer screenshot.png screenshot.heic -q 70
  heifer screenshot.png screenshot.heic --lossless
  heifer photo.png photo.avif -q 70
  heifer info IMG_1234.heic";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColorSpace {
    Srgb,
    DisplayP3,
}

/// What the command line asks for.
#[derive(Debug, Default, PartialEq)]
struct Args {
    info: bool,
    remux: bool,
    inputs: Vec<PathBuf>,
    output: Option<PathBuf>,
    to: Option<String>,
    out_dir: Option<PathBuf>,
    quality: Option<u8>,
    /// `--max-size`: largest HEIC file, in bytes.
    max_size: Option<usize>,
    format: Option<EncodeFormat>,
    bit_depth: Option<u8>,
    speed: Option<EncodeSpeed>,
    sharp_yuv: bool,
    near_lossless: Option<u8>,
    keyframe_interval: Option<usize>,
    b_frames: Option<usize>,
    fps: Option<f64>,
    region: Option<Region>,
    color_space: Option<ColorSpace>,
    partial: bool,
    tone_map: Option<ToneMapCurve>,
    frame: Option<usize>,
    strip_gps: bool,
    strip_exif: bool,
    strip_xmp: bool,
    strip_iptc: bool,
    aux: bool,
    depth: bool,
    gain_map: bool,
    /// `--json`: `info` prints one JSON array instead of text.
    json: bool,
    /// `--frames`: write the frames of the image sequence.
    frames: bool,
    force: bool,
}

impl Args {
    /// Whether an auxiliary image should be written next to the output.
    fn wants_aux(&self) -> bool {
        self.aux || self.depth || self.gain_map
    }
}

/// A file size: bytes, or with a `K`/`KB` (1000) or `M`/`MB` (1000000) suffix.
fn parse_size(text: &str) -> Result<usize, String> {
    let lower = text.trim().to_lowercase();
    let (number, unit) = match lower.trim_end_matches('b') {
        n if n.ends_with('k') => (&n[..n.len() - 1], 1_000.0),
        n if n.ends_with('m') => (&n[..n.len() - 1], 1_000_000.0),
        n => (n, 1.0),
    };
    number
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * unit).round() as usize)
        .filter(|&v| v > 0)
        .ok_or(format!("size must be like 500K or 2M, not `{text}`"))
}

/// HEIC coding mode named on the command line.
fn parse_format(name: &str) -> Result<EncodeFormat, String> {
    match name.to_lowercase().as_str() {
        "420" | "420p" | "yuv420" | "4:2:0" => Ok(EncodeFormat::Ycbcr420),
        "422" | "yuv422" | "4:2:2" => Ok(EncodeFormat::Ycbcr422),
        "444" | "yuv444" | "4:4:4" => Ok(EncodeFormat::Ycbcr444),
        "lossless" | "rgb" => Ok(EncodeFormat::Lossless),
        _ => Err(format!(
            "unknown HEIC format `{name}`: use 420, 422, 444 or lossless"
        )),
    }
}

fn parse_speed(name: &str) -> Result<EncodeSpeed, String> {
    match name.to_lowercase().as_str() {
        "fastest" => Ok(EncodeSpeed::Fastest),
        "fast" => Ok(EncodeSpeed::Fast),
        "medium" | "default" => Ok(EncodeSpeed::Medium),
        "thorough" => Ok(EncodeSpeed::Thorough),
        "slow" => Ok(EncodeSpeed::Slow),
        _ => Err(format!(
            "unknown speed preset `{name}`: use fastest, fast, medium, thorough or slow"
        )),
    }
}

fn parse_region(text: &str) -> Result<Region, String> {
    let parts: Vec<&str> = text.split(',').collect();
    if parts.len() != 4 {
        return Err(format!("region must be x,y,w,h, not `{text}`"));
    }
    let nums: Result<Vec<u32>, _> = parts.iter().map(|p| p.trim().parse::<u32>()).collect();
    let nums = nums.map_err(|_| format!("region must be x,y,w,h of integers, not `{text}`"))?;
    if nums[2] == 0 || nums[3] == 0 {
        return Err(format!("region width and height must be > 0, not `{text}`"));
    }
    Ok(Region::new(nums[0], nums[1], nums[2], nums[3]))
}

fn parse_color_space(name: &str) -> Result<ColorSpace, String> {
    match name.to_lowercase().as_str() {
        "srgb" => Ok(ColorSpace::Srgb),
        "display-p3" | "display_p3" | "p3" => Ok(ColorSpace::DisplayP3),
        _ => Err(format!(
            "unknown color space `{name}`: use srgb or display-p3"
        )),
    }
}

fn parse_tone_map(name: &str) -> Result<ToneMapCurve, String> {
    match name.to_lowercase().as_str() {
        "soft" | "soft-shoulder" | "soft_shoulder" => Ok(ToneMapCurve::SoftShoulder),
        "reinhard" => Ok(ToneMapCurve::Reinhard),
        "aces" => Ok(ToneMapCurve::Aces),
        "hable" => Ok(ToneMapCurve::Hable),
        _ => Err(format!(
            "unknown tone-map curve `{name}`: use soft, reinhard, aces or hable"
        )),
    }
}

/// Records the coding mode, rejecting a `--format` and a `--lossless` that disagree.
fn set_format(args: &mut Args, format: EncodeFormat) -> Result<(), String> {
    match args.format {
        Some(current) if current != format => {
            Err("--format and --lossless ask for different codings".into())
        }
        _ => {
            args.format = Some(format);
            Ok(())
        }
    }
}

fn parse_args(raw: impl IntoIterator<Item = String>) -> Result<Option<Args>, String> {
    let mut args = Args::default();
    let mut positional = Vec::new();
    let mut raw = raw.into_iter();
    while let Some(arg) = raw.next() {
        let mut value = |name: &str| raw.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "-V" | "--version" => {
                println!("heifer {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-q" | "--quality" => {
                let q = value(&arg)?;
                args.quality = Some(
                    q.parse::<u8>()
                        .ok()
                        .filter(|&q| q <= 100)
                        .ok_or(format!("quality must be 0 to 100, not `{q}`"))?,
                );
            }
            "-s" | "--max-size" => args.max_size = Some(parse_size(&value(&arg)?)?),
            "-t" | "--to" => args.to = Some(value(&arg)?.trim_start_matches('.').to_lowercase()),
            "--format" => {
                let format = parse_format(&value(&arg)?)?;
                set_format(&mut args, format)?;
            }
            "--lossless" => set_format(&mut args, EncodeFormat::Lossless)?,
            "--speed" => args.speed = Some(parse_speed(&value(&arg)?)?),
            "--sharp-yuv" => args.sharp_yuv = true,
            "--near-lossless" => {
                let level = value(&arg)?;
                args.near_lossless = Some(level.parse::<u8>().ok().filter(|&l| l <= 100).ok_or(
                    format!("the near-lossless level must be 0 to 100, not `{level}`"),
                )?);
            }
            "--keyframe-interval" => {
                let raw_val = value(&arg)?;
                args.keyframe_interval = Some(
                    raw_val
                        .parse::<usize>()
                        .ok()
                        .filter(|&n| n >= 1)
                        .ok_or(format!(
                            "keyframe interval must be at least 1, not `{raw_val}`"
                        ))?,
                );
            }
            "--bit-depth" => {
                let raw_val = value(&arg)?;
                args.bit_depth = Some(match raw_val.as_str() {
                    "8" => 8,
                    "10" => 10,
                    "12" => 12,
                    _ => return Err(format!("bit depth must be 8, 10 or 12, not `{raw_val}`")),
                });
            }
            "--b-frames" => {
                let raw_val = value(&arg)?;
                args.b_frames = Some(raw_val.parse::<usize>().map_err(|_| {
                    format!("b-frames must be a non-negative integer, not `{raw_val}`")
                })?);
            }
            "--fps" => {
                let raw_val = value(&arg)?;
                args.fps = Some(
                    raw_val
                        .parse::<f64>()
                        .ok()
                        .filter(|&f| f.is_finite() && f > 0.0)
                        .ok_or(format!("fps must be a positive number, not `{raw_val}`"))?,
                );
            }
            "--aux" => args.aux = true,
            "--depth" => args.depth = true,
            "--json" => args.json = true,
            "--gain-map" => args.gain_map = true,
            "--frames" => args.frames = true,
            "--frame" => {
                let raw_val = value(&arg)?;
                args.frame = Some(raw_val.parse::<usize>().map_err(|_| {
                    format!("frame index must be a non-negative integer, not `{raw_val}`")
                })?);
            }
            "--region" => args.region = Some(parse_region(&value(&arg)?)?),
            "--color-space" => args.color_space = Some(parse_color_space(&value(&arg)?)?),
            "--partial" => args.partial = true,
            "--tone-map" => args.tone_map = Some(parse_tone_map(&value(&arg)?)?),
            "--strip-gps" => args.strip_gps = true,
            "--strip-exif" => args.strip_exif = true,
            "--strip-xmp" => args.strip_xmp = true,
            "--strip-iptc" => args.strip_iptc = true,
            "-o" | "--out-dir" => args.out_dir = Some(PathBuf::from(value(&arg)?)),
            "-f" | "--force" => args.force = true,
            s if s.starts_with('-') && s.len() > 1 => return Err(format!("unknown option `{s}`")),
            _ => positional.push(PathBuf::from(arg)),
        }
    }
    if positional.first().is_some_and(|p| p.as_os_str() == "info") {
        positional.remove(0);
        args.info = true;
    } else if positional.first().is_some_and(|p| p.as_os_str() == "remux") {
        positional.remove(0);
        args.remux = true;
        if positional.len() != 2 {
            return Err("`remux` requires <input> and <output>".into());
        }
        args.output = positional.pop();
    } else if args.to.is_none()
        && args.out_dir.is_none()
        && (positional.len() == 2
            || (positional.len() > 2 && positional.last().is_some_and(|p| takes_frames(p))))
    {
        args.output = positional.pop();
    } else if args.to.is_none() && !positional.is_empty() {
        return Err("give an output file, or `--to <format>` for several files".into());
    }
    if positional.is_empty() {
        if args.json && !args.info {
            return Err("`--json` only applies to `heifer info`".into());
        }
        return Ok(None);
    }
    let folder_to = args.to.as_deref().filter(|_| !args.info && !args.remux);
    args.inputs = expand_inputs(positional, folder_to)?;
    if args.inputs.len() > 1
        && let Some(out) = &args.output
        && (args.remux || args.frames || !takes_frames(out))
    {
        return Err("give a sequence output, or `--to <format>` for several files".into());
    }
    if args.json && !args.info {
        return Err("`--json` only applies to `heifer info`".into());
    }
    Ok(Some(args))
}

// Only expand the last component; the parent is always a literal directory. Folders are accepted
// when converting to the format `folder_to`.
fn expand_inputs(inputs: Vec<PathBuf>, folder_to: Option<&str>) -> Result<Vec<PathBuf>, String> {
    let mut expanded = Vec::new();
    for path in inputs {
        let folder = folder_to.is_some() && path.is_dir();
        let pattern = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| name.contains(['*', '?']) && !path.exists());
        if !folder && pattern.is_none() {
            expanded.push(path);
            continue;
        }
        let dir = if folder {
            path.as_path()
        } else {
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
        };
        let start = expanded.len();
        let include_dotfiles = pattern.is_some_and(|p| p.starts_with('.'));
        let entries = std::fs::read_dir(dir).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("no file matches {}", path.display())
            } else {
                format!("{}: {e}", dir.display())
            }
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let name = entry.file_name();
            // Match shell expansion, and don't pick up AppleDouble sidecars in folders.
            if !include_dotfiles && name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let item = if folder {
                path.join(&name)
            } else {
                path.with_file_name(&name)
            };
            let matches = match pattern {
                Some(p) => name.to_str().is_some_and(|name| matches_name(p, name)),
                // Converting to WebP next to the inputs leaves outputs that are not inputs.
                None => {
                    is_heif(&item)
                        || is_avif(&item)
                        || (is_webp(&item) && folder_to != Some("webp"))
                }
            };
            if matches && item.is_file() {
                expanded.push(item);
            }
        }
        if expanded.len() == start {
            return Err(format!("no file matches {}", path.display()));
        }
        expanded[start..].sort();
    }
    Ok(expanded)
}

fn matches_name(pattern: &str, name: &str) -> bool {
    // When a literal fails after a star, let that star consume one more character.
    let mut chars = name.chars();
    let mut tokens = pattern.chars().peekable();
    let mut star = None;
    while let Some(c) = chars.clone().next() {
        match tokens.peek().copied() {
            Some('*') => {
                tokens.next();
                star = Some((tokens.clone(), chars.clone()));
            }
            Some(p)
                if p == '?'
                    || p == c
                    || (cfg!(windows) && p.to_lowercase().eq(c.to_lowercase())) =>
            {
                tokens.next();
                chars.next();
            }
            _ => match &mut star {
                Some((after, consumed)) if consumed.clone().next().is_some() => {
                    consumed.next();
                    chars = consumed.clone();
                    tokens = after.clone();
                }
                _ => return false,
            },
        }
    }
    tokens.all(|p| p == '*')
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("error: {e}\n\nRun `heifer --help` for usage.");
            return ExitCode::from(2);
        }
    };
    heifer::image_crate::register_image_decoder_hooks();

    if args.info && args.json {
        return print_info_json(&args.inputs);
    }

    if !args.info
        && !args.remux
        && !args.frames
        && args.inputs.len() > 1
        && let Some(out) = args.output.as_deref().filter(|o| takes_frames(o))
    {
        let refs: Vec<&Path> = args.inputs.iter().map(PathBuf::as_path).collect();
        if let Err(e) = write_sequence_paths(&refs, out, &args) {
            eprintln!("{}: {e}", out.display());
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    let mut failed = 0;
    // Inputs with the same name in different folders map to one output: with --force, each
    // would silently replace the one before.
    let mut written = std::collections::HashSet::new();
    for input in &args.inputs {
        let result = if args.info {
            info(input)
        } else if args.remux {
            let out = args.output.as_deref().expect("checked");
            remux_file(input, out, &args)
        } else {
            output_path(input, &args).and_then(|out| {
                if written.insert(out.clone()) {
                    convert(input, &out, &args)
                } else {
                    Err(format!(
                        "{} is the output of an earlier input",
                        out.display()
                    ))
                }
            })
        };
        if let Err(e) = result {
            eprintln!("{}: {e}", input.display());
            failed += 1;
        }
    }
    if failed > 0 {
        if args.inputs.len() > 1 {
            eprintln!("{failed} of {} files failed", args.inputs.len());
        }
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn output_path(input: &Path, args: &Args) -> Result<PathBuf, String> {
    if let Some(out) = &args.output {
        return Ok(out.clone());
    }
    let to = args.to.as_deref().ok_or("no output format")?;
    let name = input.file_name().ok_or("not a file name")?;
    let dir = match &args.out_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            dir.clone()
        }
        None => input.parent().map(Path::to_path_buf).unwrap_or_default(),
    };
    Ok(dir.join(name).with_extension(to))
}

fn is_heics(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_lowercase().as_str(), "heics" | "heifs" | "hifs"))
}

fn is_avis(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("avis"))
}

fn is_sequence_output(path: &Path) -> bool {
    is_heics(path) || is_avis(path)
}

/// Whether several inputs make one file of this name.
fn takes_frames(path: &Path) -> bool {
    is_sequence_output(path) || is_webp(path)
}

/// A new file next to an output, which takes its place once complete: a failure leaves an existing
/// output untouched, and the rename replaces a symbolic link instead of writing through it.
/// Removed when dropped before that.
struct Partial(PathBuf);

impl Partial {
    fn create(output: &Path) -> Result<(Self, std::io::BufWriter<std::fs::File>), String> {
        let mut number = 0;
        loop {
            let name = format!(".heifer-{}-{number}.partial", std::process::id());
            let path = output.with_file_name(name);
            // Never a file that was there before.
            match std::fs::File::create_new(&path) {
                Ok(file) => return Ok((Self(path), std::io::BufWriter::new(file))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => number += 1,
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
    }

    /// Gives the file its name. Its writer must be closed.
    fn publish(self, output: &Path) -> Result<(), String> {
        std::fs::rename(&self.0, output).map_err(|e| format!("{}: {e}", output.display()))
    }

    /// Writes a whole output.
    fn write(output: &Path, bytes: &[u8]) -> Result<(), String> {
        let (partial, mut writer) = Self::create(output)?;
        std::io::Write::write_all(&mut writer, bytes)
            .and_then(|()| std::io::Write::flush(&mut writer))
            .map_err(|e| format!("{}: {e}", output.display()))?;
        drop(writer);
        partial.publish(output)
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        // Already gone once published.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The frames of an animation (GIF, APNG, WebP, or a HEIF image sequence), upright, and their
/// durations in seconds. Those of a HEIF sequence keep their bit depth.
fn animation_images(input: &Path) -> Result<(Vec<heifer::Image>, Vec<f64>), String> {
    let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
    let is_heif = bytes.get(4..8).is_some_and(|b| b == b"ftyp");
    if is_heif && let Some(sequence) = heifer::read_sequence(&bytes).ok().flatten() {
        let mut images = heifer::decode_sequence(&bytes)
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(|e| e.to_string())?;
        for image in &mut images {
            let max = image.max_value();
            image.has_alpha &= image.data.chunks_exact(4).any(|p| p[3] < max);
        }
        return Ok((images, sequence.frames.iter().map(|f| f.duration).collect()));
    }
    let frames = animation_frames(bytes)?.into_iter().map(|frame| {
        let (numer, denom) = frame.delay().numer_denom_ms();
        let duration = f64::from(numer) / f64::from(denom.max(1)) / 1000.0;
        let image = DynamicImage::ImageRgba8(frame.into_buffer());
        (dynamic_to_heifer_image(&image), duration)
    });
    Ok(frames.unzip())
}

/// The frames of an animation, as 8-bit RGBA.
fn animation_frames(bytes: Vec<u8>) -> Result<Vec<image::Frame>, String> {
    use image::AnimationDecoder;
    let reader = std::io::Cursor::new(&bytes);
    let frames = match image::guess_format(&bytes).ok() {
        Some(ImageFormat::Gif) => image::codecs::gif::GifDecoder::new(reader)
            .map_err(|e| e.to_string())?
            .into_frames()
            .collect_frames(),
        Some(ImageFormat::Png) => {
            let decoder = image::codecs::png::PngDecoder::new(reader).map_err(|e| e.to_string())?;
            if !decoder.is_apng().map_err(|e| e.to_string())? {
                return Err("not an animation: a PNG image sequence needs an APNG".into());
            }
            decoder
                .apng()
                .map_err(|e| e.to_string())?
                .into_frames()
                .collect_frames()
        }
        _ if heifer::read_sequence(&bytes).ok().flatten().is_some() => {
            heifer_frames(bytes)?.1.collect_frames()
        }
        _ => {
            return Err(
                "not an animation: give an animated GIF or WebP, an APNG or a HEIF sequence".into(),
            );
        }
    };
    frames.map_err(|e| e.to_string())
}

/// How many times an animated input plays, 0 for ever, and its ICC profile and EXIF data, for the
/// outputs that keep them.
fn animation_details(input: &Path) -> Result<(u16, heifer::Metadata), String> {
    let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
    let mut kept = heifer::Metadata::new();
    let loops = match image::guess_format(&bytes).ok() {
        Some(ImageFormat::Gif) => {
            kept.icc_profile = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(&bytes))
                .and_then(|mut decoder| decoder.icc_profile())
                .map_err(|e| e.to_string())?;
            gif_plays(&bytes)
        }
        Some(ImageFormat::Png) => {
            let decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
            let reader = decoder.read_info().map_err(|e| e.to_string())?;
            let info = reader.info();
            kept.icc_profile = info.icc_profile.as_ref().map(|icc| icc.to_vec());
            let plays = info
                .animation_control()
                .map_or(1, |control| control.num_plays);
            u16::try_from(plays).unwrap_or(u16::MAX)
        }
        _ => {
            let sequence = heifer::read_sequence(&bytes).map_err(|e| e.to_string())?;
            // A sequence may have no still image, so nothing to hold metadata.
            let metadata = heifer::read_metadata(&bytes).unwrap_or_default();
            (kept.icc_profile, kept.exif) = (metadata.icc_profile, metadata.exif);
            sequence.map_or(1, |sequence| sequence.loop_count)
        }
    };
    Ok((loops, kept))
}

/// How many times a GIF plays, 0 for ever: once without the Netscape extension, which gives the
/// number of times to play again.
fn gif_plays(bytes: &[u8]) -> u16 {
    const NAME: &[u8] = b"\x21\xFF\x0BNETSCAPE2.0\x03\x01";
    let Some(at) = bytes.windows(NAME.len()).position(|w| w == NAME) else {
        return 1;
    };
    match bytes[at + NAME.len()..] {
        [low, high, ..] => match u16::from_le_bytes([low, high]) {
            0 => 0,
            again => again.saturating_add(1),
        },
        _ => 1,
    }
}

/// The number of frames of a HEIF sequence or an animated WebP, and the frames, upright.
fn heifer_frames(bytes: Vec<u8>) -> Result<(usize, image::Frames<'static>), String> {
    use image::AnimationDecoder;
    let orientation = exif_orientation(&bytes);
    let decoder =
        heifer::image_crate::HeifSequenceDecoder::from_vec(bytes, &heifer::Options::default())
            .map_err(|e| e.to_string())?;
    let count = decoder.len();
    let frames = decoder.into_frames().map(move |frame| {
        let frame = frame?;
        let delay = frame.delay();
        let mut image = DynamicImage::ImageRgba8(frame.into_buffer());
        image.apply_orientation(orientation);
        Ok(image::Frame::from_parts(image.into_rgba8(), 0, 0, delay))
    });
    Ok((count, image::Frames::new(Box::new(frames))))
}

/// The rotation that heifer leaves to its caller: the EXIF one of WebP and TIFF files.
fn exif_orientation(bytes: &[u8]) -> Orientation {
    (is_webp_data(bytes) || is_tiff_data(bytes))
        .then(|| heifer::read_metadata(bytes).ok()?.exif)
        .flatten()
        .and_then(|exif| Orientation::from_exif_chunk(&exif))
        .unwrap_or(Orientation::NoTransforms)
}

/// Builds [`EncodeOptions`] from command-line flags, for the format of `output`.
fn encode_options(args: &Args, output: &Path, quality: u8) -> EncodeOptions {
    let (codec, format) = if is_tiff(output) {
        (EncodeCodec::Tiff, EncodeFormat::default())
    } else if is_webp(output) && args.quality.is_none() {
        (EncodeCodec::WebP, EncodeFormat::Lossless)
    } else if is_webp(output) {
        (EncodeCodec::WebP, EncodeFormat::default())
    } else if is_avif(output) || is_avis(output) {
        (EncodeCodec::Av1, EncodeFormat::default())
    } else {
        (EncodeCodec::Hevc, EncodeFormat::default())
    };
    let mut options = EncodeOptions::new()
        .with_quality(quality)
        .with_codec(codec)
        .with_format(args.format.unwrap_or(format))
        .with_sharp_yuv(args.sharp_yuv)
        .with_near_lossless(args.near_lossless.unwrap_or(100));
    if let Some(speed) = args.speed {
        options = options.with_speed(speed);
    }
    if let Some(interval) = args.keyframe_interval {
        options = options.with_keyframe_interval(interval);
    }
    if let Some(b_frames) = args.b_frames {
        options = options.with_b_frames(b_frames);
    }
    if let Some(bit_depth) = args.bit_depth {
        options = options.with_bit_depth(bit_depth);
    }
    options
}

/// Converts a decoded `DynamicImage` into a 8-bit or 16-bit `heifer::Image`.
fn dynamic_to_heifer_image(image: &DynamicImage) -> heifer::Image {
    use image::ColorType;
    let is_16 = matches!(
        image.color(),
        ColorType::L16 | ColorType::La16 | ColorType::Rgb16 | ColorType::Rgba16
    );
    if is_16 {
        let buf = image.to_rgba16();
        let (w, h) = buf.dimensions();
        let has_alpha = buf.pixels().any(|p| p.0[3] < u16::MAX);
        heifer::Image::new(w, h, 16, has_alpha, buf.into_raw())
    } else {
        let buf = image.to_rgba8();
        let (w, h) = buf.dimensions();
        let has_alpha = buf.pixels().any(|p| p.0[3] < 255);
        let mut out = heifer::Image::filled(w, h, 8, [0, 0, 0, 255]);
        out.has_alpha = has_alpha;
        for (o, p) in out.data.chunks_exact_mut(4).zip(buf.pixels()) {
            o.copy_from_slice(&p.0.map(u16::from));
        }
        out
    }
}

/// A `.heics` output: the frames of an animated input, each with its duration, as a HEIF image
/// sequence. Also an animated `.webp` one.
fn write_sequence(input: &Path, output: &Path, args: &Args) -> Result<(), String> {
    write_sequence_paths(&[input], output, args)
}

/// Encodes one animated input or a sequence of still image files into a `.heics` file, or an
/// animated `.webp` one.
fn write_sequence_paths(inputs: &[&Path], output: &Path, args: &Args) -> Result<(), String> {
    check_animation(args)?;
    if inputs.is_empty() {
        return Err("no input frames given for .heics sequence".into());
    }
    if args.wants_aux() {
        return Err("auxiliary options (--aux, --depth, --gain-map) do not apply to .heics".into());
    }
    check_webp_only(args, output)?;
    if args.near_lossless.is_some() {
        return Err("--near-lossless does not apply to animations, which stay exact".into());
    }
    if args.max_size.is_some() {
        if is_webp(output) {
            return Err(MAX_SIZE_OUTPUTS.into());
        }
        if args.quality.is_some() {
            return Err("--max-size chooses the quality: do not give -q as well".into());
        }
        if args.format == Some(EncodeFormat::Lossless) {
            return Err("--max-size does not apply to lossless coding".into());
        }
    }
    if output.exists() && !args.force {
        return Err(format!(
            "{} exists (use --force to overwrite)",
            output.display()
        ));
    }
    let start = Instant::now();
    let mut options = encode_options(args, output, args.quality.unwrap_or(80));
    // HEIF sequences hold neither metadata nor a loop count.
    let mut metadata = heifer::Metadata::new();
    let lossless = args.format == Some(EncodeFormat::Lossless);
    let (images, durations): (Vec<heifer::Image>, Vec<f64>) = if inputs.len() == 1 {
        let (mut images, mut durations) = animation_images(inputs[0])?;
        if is_webp(output) {
            if images.iter().any(|image| image.bit_depth > 8) {
                if lossless {
                    return Err(
                        "WebP holds 8 bits per sample, fewer than this sequence: leave out \
                         --lossless to accept the loss"
                            .into(),
                    );
                }
                for image in &mut images {
                    let eight = heifer::Image::new(
                        image.width,
                        image.height,
                        8,
                        image.has_alpha,
                        image.to_rgba8().into_iter().map(u16::from).collect(),
                    );
                    *image = eight;
                }
            }
            let loops;
            (loops, metadata) = animation_details(inputs[0])?;
            apply_metadata_strips(&mut metadata.exif, args)?;
            options = options.with_loop_count(loops);
        }
        if let Some(fps) = args.fps {
            durations.fill(1.0 / fps);
        }
        (images, durations)
    } else {
        let dur = 1.0 / args.fps.unwrap_or(25.0);
        let mut images = Vec::with_capacity(inputs.len());
        for &path in inputs {
            let (mut dyn_img, icc, _) = read(path)?;
            if is_webp(output) {
                if images.is_empty() {
                    metadata.icc_profile = icc;
                } else if metadata.icc_profile != icc {
                    return Err(format!(
                        "{}: its colour profile is not the one of the first image, and an \
                         animated WebP has a single one",
                        path.display()
                    ));
                }
                dyn_img = DynamicImage::ImageRgba8(dyn_img.into_rgba8());
            }
            images.push(dynamic_to_heifer_image(&dyn_img));
        }
        let durations = vec![dur; images.len()];
        (images, durations)
    };
    // The 12 bits of a still image would make the sequence larger.
    if is_avis(output)
        && args.bit_depth.is_none()
        && images.iter().any(|i| i.bit_depth > 8)
        && !(lossless && images.iter().any(|i| i.bit_depth == 12))
    {
        options = options.with_bit_depth(10);
    }
    let (bytes, chosen_quality) = if let Some(max_bytes) = args.max_size {
        let (b, q) = heifer::encode_sequence_to_size(&images, &durations, max_bytes, &options)
            .map_err(|e| e.to_string())?;
        (b, Some(q))
    } else {
        (
            heifer::encode_sequence_with_metadata(&images, &durations, &metadata, &options)
                .map_err(|e| e.to_string())?,
            None,
        )
    };
    Partial::write(output, &bytes)?;
    let total: f64 = durations.iter().sum();
    let quality_note = chosen_quality.map_or_else(String::new, |q| format!(", q={q}"));
    let label = if inputs.len() == 1 {
        inputs[0].display().to_string()
    } else {
        format!("{} files", inputs.len())
    };
    println!(
        "{label} → {} ({} frames {}×{}, {total:.2} s, {}{quality_note}, {:.2?})",
        output.display(),
        images.len(),
        images.first().map_or(0, |i| i.width),
        images.first().map_or(0, |i| i.height),
        human(bytes.len() as u64),
        start.elapsed()
    );
    Ok(())
}

/// An `.avif` output, written with the AV1 encoder.
fn is_avif(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("avif"))
}

fn is_webp(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("webp"))
}

/// Whether the content of a file is WebP, whatever its name.
fn is_webp_data(bytes: &[u8]) -> bool {
    bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP")
}

fn is_tiff(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_lowercase().as_str(), "tif" | "tiff"))
}

/// Whether the content of a file is TIFF or BigTIFF, whatever its name.
fn is_tiff_data(bytes: &[u8]) -> bool {
    matches!(
        bytes.first_chunk(),
        Some(b"II*\0" | b"MM\0*" | b"II+\0" | b"MM\0+")
    )
}

fn is_heif(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_lowercase().as_str(), "heic" | "heif" | "hif"))
}

/// A decoded image, upright, with its ICC profile and EXIF data.
type Decoded = (DynamicImage, Option<Vec<u8>>, Option<Vec<u8>>);

/// Strips EXIF or GPS from `exif` when requested by CLI flags.
fn apply_metadata_strips(exif: &mut Option<Vec<u8>>, args: &Args) -> Result<(), String> {
    if args.strip_exif {
        *exif = None;
    } else if args.strip_gps
        && let Some(raw) = exif.take()
    {
        *exif = Some(heifer::strip_exif_gps(&raw).map_err(|e| e.to_string())?);
    }
    Ok(())
}

/// Losslessly remuxes a HEIF/AVIF file to strip or edit metadata without re-encoding pixels.
fn remux_file(input: &Path, output: &Path, args: &Args) -> Result<(), String> {
    if !is_heif(input) && !is_avif(input) && !is_heics(input) && !is_avis(input) {
        return Err("`remux` only supports HEIC/HEIF/HEICS/AVIF/AVIS inputs".into());
    }
    if output.exists() && !args.force {
        return Err(format!(
            "{} exists (use --force to overwrite)",
            output.display()
        ));
    }
    let start = Instant::now();
    let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
    let mut patch = MetadataPatch::new().with_strip_gps(args.strip_gps);
    if args.strip_exif {
        patch = patch.with_exif(MetadataAction::Remove);
    }
    if args.strip_xmp {
        patch = patch.with_xmp(MetadataAction::Remove);
    }
    if args.strip_iptc {
        patch = patch.with_iptc(MetadataAction::Remove);
    }
    let out_bytes = heifer::remux_metadata(&bytes, &patch).map_err(|e| e.to_string())?;
    Partial::write(output, &out_bytes)?;
    println!(
        "{} → {} (remuxed, {}, {:.2?})",
        input.display(),
        output.display(),
        human(out_bytes.len() as u64),
        start.elapsed()
    );
    Ok(())
}

fn image_u8_to_dynamic(img: heifer::Image<u8>) -> Result<DynamicImage, String> {
    let buffer = ImageBuffer::<Rgba<u8>, _>::from_raw(img.width, img.height, img.data)
        .ok_or("decoded image has unexpected buffer size")?;
    Ok(DynamicImage::ImageRgba8(buffer))
}

/// An image of any depth, on 16 bits per sample.
fn image_u16_to_dynamic(mut img: heifer::Image) -> Result<DynamicImage, String> {
    let max = u32::from(img.max_value());
    if max != 0xFFFF {
        for sample in &mut img.data {
            *sample = ((u32::from(*sample) * 0xFFFF + max / 2) / max) as u16;
        }
    }
    let buffer = ImageBuffer::<Rgba<u16>, _>::from_raw(img.width, img.height, img.data)
        .ok_or("decoded image has unexpected buffer size")?;
    Ok(DynamicImage::ImageRgba16(buffer))
}

/// Whether the pixels of an RGBA image are all gray.
fn is_gray(image: &DynamicImage) -> bool {
    fn gray<T: PartialEq>(data: &[T]) -> bool {
        data.chunks_exact(4).all(|p| p[0] == p[1] && p[1] == p[2])
    }
    match image {
        DynamicImage::ImageRgba8(image) => gray(image),
        DynamicImage::ImageRgba16(image) => gray(image),
        _ => false,
    }
}

/// Decodes an input according to `--frame`, `--tone-map`, `--region`, `--color-space`, and
/// `--strip-*` options.
fn read_with_args(input: &Path, args: &Args) -> Result<Decoded, String> {
    let heif_like = is_heif(input) || is_avif(input) || is_heics(input) || is_avis(input);
    if args.partial && heif_like {
        return read_partial(input, args);
    }
    if args.frame.is_none()
        && args.region.is_none()
        && args.color_space.is_none()
        && args.tone_map.is_none()
    {
        let (img, icc, mut exif) = read(input)?;
        apply_metadata_strips(&mut exif, args)?;
        return Ok((img, icc, exif));
    }

    if !heif_like && args.tone_map.is_some() {
        return Err("--tone-map only applies to HEIC/HEICS/AVIF/AVIS inputs".into());
    }
    if !heif_like && !is_webp(input) && args.frame.is_some() {
        return Err("--frame only applies to HEIC/HEICS/AVIF/AVIS/WebP inputs".into());
    }
    if !heif_like && !is_webp(input) && !is_tiff(input) && args.color_space.is_some() {
        return Err("--color-space only applies to HEIC/HEICS/AVIF/AVIS/WebP/TIFF inputs".into());
    }
    if !heif_like && args.frame.is_none() {
        let (mut img, icc, mut exif) = read_in(input, args.color_space)?;
        if let Some(r) = args.region {
            img = img.crop_imm(r.x, r.y, r.width, r.height);
        }
        apply_metadata_strips(&mut exif, args)?;
        return Ok((img, icc, exif));
    }

    let opts = Options::default();
    // Display P3 pixel values are only correct when the file says so.
    let p3_icc = matches!(args.color_space, Some(ColorSpace::DisplayP3))
        .then(p3_profile::display_p3_profile);
    if let Some(frame_idx) = args.frame {
        check_frame_colors(args)?;
        let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
        let seq = heifer::read_sequence(&bytes)
            .map_err(|e| e.to_string())?
            .ok_or("no image sequence in this file")?;
        if frame_idx >= seq.frames.len() {
            return Err(format!(
                "frame index {frame_idx} out of range (sequence has {} frames)",
                seq.frames.len()
            ));
        }
        let frame = heifer::decode_sequence_with_options(&bytes, &opts)
            .map_err(|e| e.to_string())?
            .nth(frame_idx)
            .ok_or("missing sequence frame")?
            .map_err(|e| e.to_string())?;
        let buffer =
            ImageBuffer::<Rgba<u8>, _>::from_raw(frame.width, frame.height, frame.to_rgba8())
                .ok_or("frame of an unexpected size")?;
        let mut img = DynamicImage::ImageRgba8(buffer);
        img.apply_orientation(exif_orientation(&bytes));
        let img = match args.region {
            Some(r) => img.crop_imm(r.x, r.y, r.width, r.height),
            None => img,
        };
        return Ok((img, None, None));
    }

    if let Some(curve) = args.tone_map {
        let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
        let hdr = heifer::decode_hdr_with_options(&bytes, &opts, f32::INFINITY)
            .map_err(|e| e.to_string())?;
        if hdr.gain_map_failed {
            eprintln!("{}: damaged HDR gain map, left out", input.display());
        }
        let out = match args.color_space {
            Some(ColorSpace::DisplayP3) => hdr.to_display_p3_rgba8_with(curve),
            _ => hdr.to_srgb_rgba8_with(curve),
        };
        let mut img = image_u8_to_dynamic(out)?;
        if let Some(r) = args.region {
            img = img.crop_imm(r.x, r.y, r.width, r.height);
        }
        let mut exif = upright_exif(&bytes);
        apply_metadata_strips(&mut exif, args)?;
        return Ok((img, p3_icc, exif));
    }

    if let Some(r) = args.region {
        let img = match args.color_space {
            Some(ColorSpace::DisplayP3) => {
                let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
                let full =
                    heifer::decode_display_p3_rgba8(&bytes, &opts).map_err(|e| e.to_string())?;
                image_u8_to_dynamic(full)?.crop_imm(r.x, r.y, r.width, r.height)
            }
            Some(ColorSpace::Srgb) => {
                let file = std::fs::File::open(input).map_err(|e| e.to_string())?;
                let reader = std::io::BufReader::new(file);
                let roi = heifer::decode_reader_region_srgb_rgba8(reader, r, &opts)
                    .map_err(|e| e.to_string())?;
                image_u8_to_dynamic(roi)?
            }
            None => {
                let file = std::fs::File::open(input).map_err(|e| e.to_string())?;
                let reader = std::io::BufReader::new(file);
                let roi = heifer::decode_reader_region_rgba8(reader, r, &opts)
                    .map_err(|e| e.to_string())?;
                image_u8_to_dynamic(roi)?
            }
        };
        return Ok((img, p3_icc, None));
    }

    let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
    let out = match args.color_space {
        Some(ColorSpace::DisplayP3) => {
            heifer::decode_display_p3_rgba8(&bytes, &opts).map_err(|e| e.to_string())?
        }
        Some(ColorSpace::Srgb) | None => {
            heifer::decode_srgb_rgba8(&bytes, &opts).map_err(|e| e.to_string())?
        }
    };
    let mut exif = upright_exif(&bytes);
    apply_metadata_strips(&mut exif, args)?;
    Ok((image_u8_to_dynamic(out)?, p3_icc, exif))
}

/// Decodes what can be of a HEIC or AVIF photo, for `--partial`.
fn read_partial(input: &Path, args: &Args) -> Result<Decoded, String> {
    if args.frame.is_some()
        || args.region.is_some()
        || args.tone_map.is_some()
        || matches!(args.color_space, Some(ColorSpace::DisplayP3))
    {
        return Err("--partial only goes with --color-space srgb".into());
    }
    let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
    let options = Options::default();
    let control = heifer::DecodeControl::new().with_damaged_tiles();
    let info = heifer::read_info(&bytes).map_err(|e| e.to_string())?;
    let srgb = args.color_space.is_some();
    let image = if info.bit_depth > 8 {
        let image = if srgb {
            heifer::decode_srgb_with_control(&bytes, &options, &control)
        } else {
            heifer::decode_with_control(&bytes, &options, &control)
        };
        image_u16_to_dynamic(image.map_err(|e| e.to_string())?)?
    } else {
        let image = if srgb {
            heifer::decode_srgb_rgba8_with_control(&bytes, &options, &control)
        } else {
            heifer::decode_rgba8_with_control(&bytes, &options, &control)
        };
        image_u8_to_dynamic(image.map_err(|e| e.to_string())?)?
    };
    let image = match (info.has_alpha, info.bit_depth > 8) {
        (true, _) => image,
        (false, true) => DynamicImage::ImageRgb16(image.into_rgb16()),
        (false, false) => DynamicImage::ImageRgb8(image.into_rgb8()),
    };
    if control.damaged_tiles() > 0 {
        let (input, tiles) = (input.display(), control.damaged_tiles());
        eprintln!("{input}: incomplete image, {tiles} damaged or missing tiles");
    }
    // The metadata may be lost too.
    let icc = heifer::read_metadata(&bytes)
        .ok()
        .and_then(|m| m.icc_profile);
    let mut exif = upright_exif(&bytes);
    apply_metadata_strips(&mut exif, args)?;
    Ok((image, icc.filter(|_| !srgb), exif))
}

/// The EXIF data of a file whose decoded pixels are upright: no viewer must rotate them again.
fn upright_exif(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut exif = heifer::read_metadata(bytes).ok()?.exif?;
    let _ = Orientation::remove_from_exif_chunk(&mut exif);
    Some(exif)
}

/// Decodes any supported file.
fn read(input: &Path) -> Result<Decoded, String> {
    read_in(input, None)
}

/// Like [`read`], in a colour space that is not the one of the file; only for WebP and TIFF.
fn read_in(input: &Path, color_space: Option<ColorSpace>) -> Result<Decoded, String> {
    let mut reader = ImageReader::open(input)
        .and_then(ImageReader::with_guessed_format)
        .map_err(|e| e.to_string())?;
    // The content if `image` knows it, or the name: it does not know BigTIFF.
    if let Some(ImageFormat::WebP | ImageFormat::Tiff) = reader.format() {
        return read_with_heifer(input, color_space);
    }
    if color_space.is_some() {
        return Err("--color-space: the content of this file is not WebP or TIFF".into());
    }
    reader.no_limits();
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let icc = decoder.icc_profile().ok().flatten();
    let mut exif = decoder.exif_metadata().ok().flatten();
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    image.apply_orientation(orientation);
    // The pixels are upright now: no viewer must rotate them again.
    if let Some(exif) = &mut exif {
        let _ = Orientation::remove_from_exif_chunk(exif);
    }
    Ok((image, icc, exif))
}

/// Decodes a WebP or TIFF file with heifer rather than `image`.
fn read_with_heifer(input: &Path, color_space: Option<ColorSpace>) -> Result<Decoded, String> {
    let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
    // As for the files that `image` reads.
    let options = Options::default().with_max_pixels(u64::MAX);
    let metadata = heifer::read_metadata(&bytes).map_err(|e| e.to_string())?;
    let info = heifer::read_info(&bytes).map_err(|e| e.to_string())?;
    let icc = match color_space {
        None => metadata.icc_profile,
        Some(ColorSpace::Srgb) => None,
        Some(ColorSpace::DisplayP3) => Some(p3_profile::display_p3_profile()),
    };
    let mut image = if info.bit_depth > 8 {
        let decoded = match color_space {
            None => heifer::decode_with_options(&bytes, &options),
            Some(ColorSpace::Srgb) => heifer::decode_srgb_with_options(&bytes, &options),
            Some(ColorSpace::DisplayP3) => heifer::decode_display_p3_with_options(&bytes, &options),
        };
        image_u16_to_dynamic(decoded.map_err(|e| e.to_string())?)?
    } else {
        let decoded = match color_space {
            None => heifer::decode_rgba8(&bytes, &options),
            Some(ColorSpace::Srgb) => heifer::decode_srgb_rgba8(&bytes, &options),
            Some(ColorSpace::DisplayP3) => heifer::decode_display_p3_rgba8(&bytes, &options),
        };
        image_u8_to_dynamic(decoded.map_err(|e| e.to_string())?)?
    };
    // Scans are often gray. Their pixels are not with an RGB profile, which needs RGB ones.
    let gray = is_tiff_data(&bytes)
        && icc
            .as_deref()
            .is_none_or(|icc| icc.get(16..20) == Some(b"GRAY"))
        && is_gray(&image);
    image = match (gray, info.has_alpha, info.bit_depth > 8) {
        (false, true, _) => image,
        (false, false, false) => DynamicImage::ImageRgb8(image.into_rgb8()),
        (false, false, true) => DynamicImage::ImageRgb16(image.into_rgb16()),
        (true, false, false) => DynamicImage::ImageLuma8(image.into_luma8()),
        (true, false, true) => DynamicImage::ImageLuma16(image.into_luma16()),
        (true, true, false) => DynamicImage::ImageLumaA8(image.into_luma_alpha8()),
        (true, true, true) => DynamicImage::ImageLumaA16(image.into_luma_alpha16()),
    };
    image.apply_orientation(exif_orientation(&bytes));
    let mut exif = metadata.exif;
    // The pixels are upright now: no viewer must rotate them again.
    if let Some(exif) = &mut exif {
        let _ = Orientation::remove_from_exif_chunk(exif);
    }
    Ok((image, icc, exif))
}

const MAX_SIZE_OUTPUTS: &str = "--max-size only applies to HEIC/HEICS/AVIF/AVIS output";

/// Rejects the options of WebP files, and bit depths, for other ones.
fn check_webp_only(args: &Args, output: &Path) -> Result<(), String> {
    let lossless = encode_options(args, output, 0).format == EncodeFormat::Lossless;
    if args.sharp_yuv && (!is_webp(output) || lossless) {
        return Err("--sharp-yuv only applies to lossy WebP output: a .webp with -q".into());
    }
    if args.near_lossless.is_some() && (!is_webp(output) || !lossless) {
        return Err("--near-lossless only applies to lossless WebP output".into());
    }
    let av1 = is_avif(output) || is_avis(output);
    if let Some(depth) = args.bit_depth
        && !(av1 || depth < 12 && (is_heif(output) || is_heics(output)))
    {
        return Err("--bit-depth only applies to HEIC and AVIF output, and 12 to AVIF".into());
    }
    Ok(())
}

/// Rejects the options that change the colours of a photo where frames keep theirs.
fn check_frame_colors(args: &Args) -> Result<(), String> {
    if args.color_space.is_some() || args.tone_map.is_some() {
        return Err("--color-space and --tone-map do not apply to the frames of a sequence".into());
    }
    Ok(())
}

/// Rejects the options of single images for an animated output.
fn check_animation(args: &Args) -> Result<(), String> {
    if args.region.is_some() || args.frame.is_some() {
        return Err("--region and --frame do not apply to animated outputs".into());
    }
    check_frame_colors(args)
}

/// Rejects HEIC/HEICS options when the output format does not support them.
fn check_heic_only(args: &Args, output: &Path) -> Result<(), String> {
    check_webp_only(args, output)?;
    if !is_sequence_output(output)
        && (args.keyframe_interval.is_some() || args.b_frames.is_some() || args.fps.is_some())
    {
        return Err(
            "--keyframe-interval, --b-frames and --fps only apply to .heics/.avis sequence output, \
             and --fps to an animated .webp (with --frames)"
                .into(),
        );
    }
    let encoded = is_heif(output) || is_avif(output) || is_avis(output) || is_webp(output);
    if !encoded && args.format.is_some() {
        return Err("the coding mode only applies to HEIC/HEICS/AVIF/AVIS/WebP output".into());
    }
    if !encoded && args.speed.is_some() {
        return Err("--speed only applies to HEIC/HEICS/AVIF/AVIS/WebP output".into());
    }
    if args.max_size.is_some() {
        if !is_heif(output) && !is_avif(output) && !is_avis(output) {
            return Err(MAX_SIZE_OUTPUTS.into());
        }
        if args.quality.is_some() {
            return Err("--max-size chooses the quality: do not give -q as well".into());
        }
        if args.format == Some(EncodeFormat::Lossless) {
            return Err("--max-size does not apply to lossless coding".into());
        }
    }
    Ok(())
}

fn convert(input: &Path, output: &Path, args: &Args) -> Result<(), String> {
    if args.frames {
        return write_frames(input, output, args);
    }
    if is_sequence_output(output) {
        return write_sequence(input, output, args);
    }
    check_heic_only(args, output)?;
    if args.wants_aux() && !is_heif(input) {
        return Err("auxiliary images can only be extracted from HEIC/HEIF input".into());
    }
    if output.exists() && !args.force {
        return Err(format!(
            "{} exists (use --force to overwrite)",
            output.display()
        ));
    }
    let start = Instant::now();
    let aux_bytes = if args.wants_aux() {
        Some(std::fs::read(input).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let (image, icc, exif) = read_with_args(input, args).map_err(|e| match sequence_frames(input) {
        Some(n) if args.frame.is_none() => format!("{e} (the file holds an image sequence of {n} frames: use --frames or --frame <index>)"),
        _ => e,
    })?;
    let (partial, mut writer) = Partial::create(output)?;

    // Encoders that keep the metadata, for the formats that store it; others through `image`.
    let format = if is_heif(output) || is_avif(output) {
        None
    } else {
        Some(
            ImageFormat::from_path(output)
                .map_err(|_| format!("unknown output format for {}", output.display()))?,
        )
    };
    let mut fitted_quality = None;
    let result = match format {
        None if args.max_size.is_some() => {
            let max = args.max_size.expect("checked");
            let encode = |quality: u8| -> Result<Vec<u8>, String> {
                let mut bytes = Vec::new();
                let options = encode_options(args, output, quality);
                write(
                    HeifEncoder::with_options(&mut bytes, options),
                    &image,
                    icc.clone(),
                    exif.clone(),
                )?;
                Ok(bytes)
            };
            match heifer::fit_to_size(max, encode)? {
                Some((bytes, quality)) => {
                    fitted_quality = Some(quality);
                    std::io::Write::write_all(&mut writer, &bytes).map_err(|e| e.to_string())
                }
                None => Err(format!(
                    "the image does not fit in {}, even at quality 0",
                    human(max as u64)
                )),
            }
        }
        None => {
            let options = encode_options(args, output, args.quality.unwrap_or(80));
            write(
                HeifEncoder::with_options(&mut writer, options),
                &image,
                icc,
                exif,
            )
        }
        Some(ImageFormat::Jpeg) => {
            // JPEG has no alpha channel.
            let rgb = DynamicImage::ImageRgb8(image.to_rgb8());
            let encoder = JpegEncoder::new_with_quality(&mut writer, args.quality.unwrap_or(90));
            // The encoder writes a damaged file if they are longer than a segment, as those of
            // TIFF files edited in Photoshop can be.
            const MAX_EXIF: usize = 65_527;
            let fits = |exif: &Vec<u8>| exif.len() <= MAX_EXIF;
            let mut exif = exif;
            // Sony cameras leave tens of kilobytes that no tag refers to at the end.
            if let Some(exif) = &mut exif
                && let Some(end) = heifer::Exif::parse(exif).and_then(|e| e.referenced_len())
                && end <= MAX_EXIF
            {
                exif.truncate(MAX_EXIF);
            }
            if exif.as_ref().is_some_and(|exif| !fits(exif)) {
                eprintln!("{}: EXIF data too long for JPEG, left out", input.display());
            }
            write(encoder, &rgb, icc, exif.filter(fits))
        }
        Some(ImageFormat::Png) => write(PngEncoder::new(&mut writer), &image, icc, exif),
        Some(ImageFormat::WebP) => {
            let image = if image.color().has_alpha() {
                DynamicImage::ImageRgba8(image.to_rgba8())
            } else {
                DynamicImage::ImageRgb8(image.to_rgb8())
            };
            let options = encode_options(args, output, args.quality.unwrap_or(80));
            write(
                HeifEncoder::with_options(&mut writer, options),
                &image,
                icc,
                exif,
            )
        }
        Some(ImageFormat::Tiff) => write(
            HeifEncoder::with_options(&mut writer, encode_options(args, output, 80)),
            &image,
            icc,
            exif,
        ),
        Some(format) => image
            .write_to(&mut writer, format)
            .map_err(|e| e.to_string()),
    };
    result.and_then(|()| std::io::Write::flush(&mut writer).map_err(|e| e.to_string()))?;
    drop(writer);
    partial.publish(output)?;
    let size = std::fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    let quality = fitted_quality.map_or(String::new(), |q| format!(", quality {q}"));
    println!(
        "{} → {} ({}×{}, {}{quality}, {:.2?})",
        input.display(),
        output.display(),
        image.width(),
        image.height(),
        human(size),
        start.elapsed()
    );
    if let Some(bytes) = &aux_bytes {
        write_auxiliary(output, bytes, args)?;
    }
    if let Some(n) = sequence_frames(input).filter(|&n| n > 1) {
        println!("  also holds an image sequence of {n} frames: add --frames to extract them");
    }
    Ok(())
}

/// The number of frames of the image sequence of a HEIF or WebP input, if it has one.
fn sequence_frames(input: &Path) -> Option<usize> {
    let bytes = std::fs::read(input).ok()?;
    if !bytes.get(4..8).is_some_and(|b| b == b"ftyp") && !is_webp_data(&bytes) {
        return None;
    }
    heifer::read_sequence(&bytes)
        .ok()
        .flatten()
        .map(|seq| seq.frames.len())
}

/// Path of frame `index` (from 0) of `count`, after `output`: `out-001.png`, with at least
/// three digits.
fn frame_path(output: &Path, index: usize, count: usize) -> PathBuf {
    let digits = count.to_string().len().max(3);
    let stem = output.file_stem().unwrap_or_default().to_string_lossy();
    let ext = output.extension().unwrap_or_default().to_string_lossy();
    output.with_file_name(format!("{stem}-{:0digits$}.{ext}", index + 1))
}

/// `--frames`: writes every frame of the image sequence, in display order.
fn write_frames(input: &Path, output: &Path, args: &Args) -> Result<(), String> {
    if is_heif(output) {
        return Err("--frames writes images: give a PNG, JPEG, WebP... output".into());
    }
    if is_webp(output) {
        return write_sequence(input, output, args);
    }
    if args.format.is_some() || args.max_size.is_some() || args.wants_aux() {
        return Err("--frames cannot be combined with HEIC or auxiliary image options".into());
    }
    check_webp_only(args, output)?;
    let ext = output
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase);
    if matches!(ext.as_deref(), Some("gif" | "apng")) {
        return write_animation(input, output, args, ext.as_deref() == Some("apng"));
    }
    if args.frame.is_some() {
        return Err("--frames writes them all: do not give --frame as well".into());
    }
    check_frame_colors(args)?;
    let format = ImageFormat::from_path(output)
        .map_err(|_| format!("unknown output format for {}", output.display()))?;
    let start = Instant::now();
    let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
    let seq = heifer::read_sequence(&bytes)
        .map_err(|e| e.to_string())?
        .ok_or("no image sequence in this file")?;
    let count = seq.frames.len();
    let paths: Vec<PathBuf> = (0..count).map(|i| frame_path(output, i, count)).collect();
    // Check every target before writing any, so that a conflict leaves no partial output.
    if !args.force
        && let Some(p) = paths.iter().find(|p| p.exists())
    {
        return Err(format!("{} exists (use --force to overwrite)", p.display()));
    }
    let orientation = exif_orientation(&bytes);
    let frames = heifer::decode_sequence(&bytes).map_err(|e| e.to_string())?;
    let mut size = (seq.width, seq.height);
    for (frame, path) in frames.zip(&paths) {
        let frame = frame.map_err(|e| e.to_string())?;
        let buffer =
            ImageBuffer::<Rgba<u8>, _>::from_raw(frame.width, frame.height, frame.to_rgba8())
                .ok_or("frame of an unexpected size")?;
        let mut image = DynamicImage::ImageRgba8(buffer);
        image.apply_orientation(orientation);
        if let Some(r) = args.region {
            image = image.crop_imm(r.x, r.y, r.width, r.height);
            if image.width() == 0 || image.height() == 0 {
                return Err("--region is outside of the frames".into());
            }
        }
        size = (image.width(), image.height());
        if matches!(format, ImageFormat::Jpeg) {
            image = DynamicImage::ImageRgb8(image.to_rgb8());
        }
        let result = if format == ImageFormat::Tiff {
            let mut file = Vec::new();
            let options = encode_options(args, path, 80);
            write(
                HeifEncoder::with_options(&mut file, options),
                &image,
                None,
                None,
            )
            .and_then(|()| std::fs::write(path, file).map_err(|e| e.to_string()))
        } else {
            image
                .save_with_format(path, format)
                .map_err(|e| e.to_string())
        };
        result.map_err(|e| format!("{}: {e}", path.display()))?;
    }
    println!(
        "{} → {} … {} ({count} frames {}×{}, {:.2} s, {:.2?})",
        input.display(),
        paths
            .first()
            .map_or(String::new(), |p| p.display().to_string()),
        paths
            .last()
            .map_or(String::new(), |p| p.display().to_string()),
        size.0,
        size.1,
        seq.duration(),
        start.elapsed()
    );
    Ok(())
}

/// Writes the auxiliary images selected by `--aux`, `--depth` and `--gain-map`.
fn write_auxiliary(output: &Path, bytes: &[u8], args: &Args) -> Result<(), String> {
    let auxiliary = heifer::auxiliary_images(bytes).map_err(|e| e.to_string())?;
    // An explicit selector must find the type it asks for; `--aux` alone is happy with none.
    if args.depth && !auxiliary.iter().any(heifer::AuxiliaryImage::is_depth) {
        return Err("no depth map in this file".into());
    }
    // ISO 21496-1 gain maps are not auxiliary images.
    let iso_gain_map =
        if args.gain_map && !auxiliary.iter().any(heifer::AuxiliaryImage::is_gain_map) {
            let map = heifer::read_gain_map(bytes).map_err(|e| e.to_string())?;
            let map = map.ok_or("no HDR gain map in this file")?;
            Some((output.with_extension("gain-map.png"), map))
        } else {
            None
        };
    let mut seen = Vec::new();
    let selected: Vec<_> = auxiliary
        .into_iter()
        .filter(|aux| {
            args.aux || (args.depth && aux.is_depth()) || (args.gain_map && aux.is_gain_map())
        })
        .map(|aux| {
            let path = auxiliary_path(output, &aux, &mut seen);
            (path, aux)
        })
        .collect();
    // Check every target before writing any, so that a conflict leaves no partial output.
    let paths = selected.iter().map(|(path, _)| path);
    for path in paths.chain(iso_gain_map.iter().map(|(path, _)| path)) {
        if path.exists() && !args.force {
            return Err(format!(
                "{} exists (use --force to overwrite)",
                path.display()
            ));
        }
    }
    for (path, aux) in selected {
        let image = heifer::decode_auxiliary(bytes, aux.id).map_err(|e| e.to_string())?;
        let grayscale = aux.is_depth() || aux.is_gain_map() || aux.is_alpha();
        write_auxiliary_png(&path, grayscale, &image)?;
        println!(
            "  {} ({} {}×{}, {}-bit)",
            path.display(),
            auxiliary_kind(&aux),
            aux.width,
            aux.height,
            aux.bit_depth
        );
    }
    if let Some((path, map)) = iso_gain_map {
        // The gamma of the gain maps of Apple, so that all the PNG files read the same way.
        let sample = |gain: &f32| (gain.powf(1.0 / 2.2) * 65535.0).round() as u16;
        let data = map.data.iter().flat_map(|gain| [sample(gain); 4]).collect();
        let image = heifer::Image::new(map.width, map.height, 16, false, data);
        write_auxiliary_png(&path, true, &image)?;
        println!(
            "  {} (HDR gain map {}×{}, 16-bit)",
            path.display(),
            map.width,
            map.height
        );
    }
    Ok(())
}

/// Path of an auxiliary image next to the main output: `photo.depth.png`, `photo.gain-map.png`,
/// then `photo.depth-<id>.png` for a second image of the same kind.
fn auxiliary_path(
    output: &Path,
    aux: &heifer::AuxiliaryImage,
    seen: &mut Vec<(&'static str, usize)>,
) -> PathBuf {
    let kind = auxiliary_slug(aux);
    let number = match seen.iter_mut().find(|(name, _)| *name == kind) {
        Some((_, number)) => {
            *number += 1;
            *number
        }
        None => {
            seen.push((kind, 1));
            1
        }
    };
    let base = output.with_extension("");
    let stem = base
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "image".into());
    let name = if number == 1 {
        format!("{stem}.{kind}.png")
    } else {
        format!("{stem}.{kind}-{}.png", aux.id)
    };
    base.with_file_name(name)
}

fn auxiliary_slug(aux: &heifer::AuxiliaryImage) -> &'static str {
    if aux.is_depth() {
        "depth"
    } else if aux.is_gain_map() {
        "gain-map"
    } else if aux.is_alpha() {
        "alpha"
    } else {
        "aux"
    }
}

fn auxiliary_kind(aux: &heifer::AuxiliaryImage) -> &'static str {
    if aux.is_depth() {
        "depth map"
    } else if aux.is_gain_map() {
        "HDR gain map"
    } else if aux.is_alpha() {
        "alpha plane"
    } else {
        "auxiliary image"
    }
}

/// Writes a decoded auxiliary image as PNG: `grayscale` for depth, alpha and gain maps, RGBA for
/// other refinements, at the coded bit depth. Samples below 8 bits are widened to 8, above to 16,
/// so that the PNG viewer sees the full range.
fn write_auxiliary_png(path: &Path, grayscale: bool, image: &heifer::Image) -> Result<(), String> {
    let (partial, mut writer) = Partial::create(path)?;
    let width = image.width;
    let height = image.height;
    let max = u32::from(image.max_value());
    let to_8 = |value: u16| ((u32::from(value) * 255 + max / 2) / max) as u8;
    let to_16 = |value: u16| ((u32::from(value) * 65535 + max / 2) / max) as u16;
    let invalid = || format!("{}: invalid image size", path.display());
    let png = match (grayscale, image.bit_depth) {
        (true, 0..=8) => {
            let data = image
                .data
                .chunks_exact(4)
                .map(|pixel| to_8(pixel[0]))
                .collect();
            DynamicImage::ImageLuma8(
                ImageBuffer::<Luma<u8>, _>::from_raw(width, height, data).ok_or_else(invalid)?,
            )
        }
        (true, _) => {
            let data = image
                .data
                .chunks_exact(4)
                .map(|pixel| to_16(pixel[0]))
                .collect();
            DynamicImage::ImageLuma16(
                ImageBuffer::<Luma<u16>, _>::from_raw(width, height, data).ok_or_else(invalid)?,
            )
        }
        (false, 0..=8) => {
            let data = image
                .data
                .chunks_exact(4)
                .flat_map(|pixel| {
                    [
                        to_8(pixel[0]),
                        to_8(pixel[1]),
                        to_8(pixel[2]),
                        to_8(pixel[3]),
                    ]
                })
                .collect();
            DynamicImage::ImageRgba8(
                ImageBuffer::<Rgba<u8>, _>::from_raw(width, height, data).ok_or_else(invalid)?,
            )
        }
        (false, _) => {
            let data = image
                .data
                .chunks_exact(4)
                .flat_map(|pixel| {
                    [
                        to_16(pixel[0]),
                        to_16(pixel[1]),
                        to_16(pixel[2]),
                        to_16(pixel[3]),
                    ]
                })
                .collect();
            DynamicImage::ImageRgba16(
                ImageBuffer::<Rgba<u16>, _>::from_raw(width, height, data).ok_or_else(invalid)?,
            )
        }
    };
    png.write_to(&mut writer, ImageFormat::Png)
        .map_err(|error| error.to_string())
        .and_then(|()| std::io::Write::flush(&mut writer).map_err(|error| error.to_string()))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    drop(writer);
    partial.publish(path)
}

fn write(
    mut encoder: impl ImageEncoder,
    image: &DynamicImage,
    icc: Option<Vec<u8>>,
    exif: Option<Vec<u8>>,
) -> Result<(), String> {
    // Formats without metadata support simply refuse it.
    if let Some(icc) = icc {
        let _ = encoder.set_icc_profile(icc);
    }
    if let Some(exif) = exif {
        let _ = encoder.set_exif_metadata(exif);
    }
    image.write_with_encoder(encoder).map_err(|e| e.to_string())
}

fn info(input: &Path) -> Result<(), String> {
    for line in info_lines(input)? {
        println!("{line}");
    }
    Ok(())
}

/// Prints one JSON array for `heifer info --json`. A file that cannot be read is still one
/// object, with `error` set, and the process exits with a failure status.
fn print_info_json(inputs: &[PathBuf]) -> ExitCode {
    let mut failed = 0;
    let mut objects = Vec::with_capacity(inputs.len());
    for input in inputs {
        match file_json(input) {
            Ok(value) => objects.push(value),
            Err(error) => {
                eprintln!("{}: {error}", input.display());
                failed += 1;
                objects.push(json::Value::object([
                    ("file", json::Value::string(input.display().to_string())),
                    ("error", json::Value::string(error)),
                ]));
            }
        }
    }
    println!("{}", json::Value::Array(objects).render());
    if failed > 0 {
        if inputs.len() > 1 {
            eprintln!("{failed} of {} files failed", inputs.len());
        }
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn push_f64(fields: &mut Vec<(&'static str, json::Value)>, name: &'static str, value: f64) {
    if let Some(number) = json::Value::finite(value) {
        fields.push((name, number));
    }
}

fn sequence_json(seq: &heifer::SequenceInfo) -> json::Value {
    let keyframes = seq.frames.iter().filter(|frame| frame.keyframe).count();
    let mut fields = vec![
        ("frames", json::Value::from_usize(seq.frames.len())),
        ("width", json::Value::from_u32(seq.width)),
        ("height", json::Value::from_u32(seq.height)),
        ("keyframes", json::Value::from_usize(keyframes)),
    ];
    push_f64(&mut fields, "duration_seconds", seq.duration());
    json::Value::Object(fields)
}

/// The size of an image once upright, as it is converted.
fn upright_size(image: &heifer::ImageInfo, bytes: &[u8]) -> (u32, u32) {
    // EXIF orientations 5 to 8 swap the axes.
    if exif_orientation(bytes).to_exif() >= 5 {
        (image.height, image.width)
    } else {
        (image.width, image.height)
    }
}

fn thumbnail_sizes(file: &heifer::HeifFile<'_>) -> Vec<(u32, u32)> {
    let thumbnails = file.referencing_items(file.primary_id, b"thmb");
    let sizes = thumbnails
        .iter()
        .filter_map(|&id| file.image_size(id).ok()?);
    sizes.collect()
}

/// One JSON object for `heifer info --json`, with the same facts as [`info_lines`].
fn file_json(input: &Path) -> Result<json::Value, String> {
    use json::Value;
    let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
    let path = input.display().to_string();
    let (webp, tiff) = (is_webp_data(&bytes), is_tiff_data(&bytes));
    if !webp && !tiff && !bytes.get(4..8).is_some_and(|b| b == b"ftyp") {
        let (image, _, _) = read(input)?;
        return Ok(Value::object([
            ("file", Value::string(path)),
            ("width", Value::from_u32(image.width())),
            ("height", Value::from_u32(image.height())),
            ("color", Value::string(format!("{:?}", image.color()))),
        ]));
    }

    let sequence = heifer::read_sequence(&bytes).ok().flatten();
    let file = match heifer::HeifFile::parse(&bytes) {
        Ok(file) => Some(file),
        Err(_) if webp || tiff => None,
        Err(_) if sequence.is_some() => {
            let mut fields = vec![("file", Value::string(path))];
            if let Some(seq) = sequence {
                fields.push(("sequence", sequence_json(&seq)));
            }
            return Ok(Value::Object(fields));
        }
        Err(e) => return Err(e.to_string()),
    };
    let image = heifer::read_info(&bytes).map_err(|e| e.to_string())?;
    let (width, height) = upright_size(&image, &bytes);
    // A grid's item type is `grid`. The codec is the first tile (`hvc1`, `av01`, …), which is
    // what a script needs. A single image has no `grid` field.
    let grid = file.as_ref().and_then(|f| f.grid(f.primary_id).ok());
    let tile = file.as_ref().filter(|_| grid.is_some()).and_then(|f| {
        let tiles = f.referenced_items(f.primary_id, b"dimg");
        tiles.iter().find_map(|&id| f.item(id).ok())
    });
    let codec = tile.map_or(image.item_type, |tile| tile.item_type.into());
    let mut fields = vec![
        ("file", Value::string(path)),
        ("width", Value::from_u32(width)),
        ("height", Value::from_u32(height)),
        ("bit_depth", Value::from_u32(u32::from(image.bit_depth))),
        ("alpha", Value::Bool(image.has_alpha)),
        ("codec", Value::string(codec.to_string().trim_end())),
    ];
    if webp {
        // As for the other formats that are not HEIF.
        let color = if image.has_alpha { "Rgba8" } else { "Rgb8" };
        fields.push(("color", Value::string(color)));
    } else if tiff {
        let (image, _, _) = read(input)?;
        fields.push(("color", Value::string(format!("{:?}", image.color()))));
    }
    if let Some(grid) = grid {
        fields.push((
            "grid",
            Value::object([
                ("columns", Value::from_u32(u32::from(grid.columns))),
                ("rows", Value::from_u32(u32::from(grid.rows))),
            ]),
        ));
    }
    fields.push(("bytes", Value::from_usize(bytes.len())));

    let mut thumbnails = Vec::new();
    for (width, height) in file.iter().flat_map(thumbnail_sizes) {
        thumbnails.push(Value::object([
            ("width", Value::from_u32(width)),
            ("height", Value::from_u32(height)),
        ]));
    }
    if !thumbnails.is_empty() {
        fields.push(("thumbnails", Value::Array(thumbnails)));
    }

    let meta = heifer::read_metadata(&bytes).map_err(|e| e.to_string())?;
    let exif = meta.exif_fields();
    let headroom = exif.as_ref().and_then(|exif| exif.apple_hdr_headroom());
    let mut auxiliary = Vec::new();
    for aux in heifer::auxiliary_images(&bytes).unwrap_or_default() {
        let mut aux_fields = vec![
            ("kind", Value::string(auxiliary_kind(&aux))),
            ("width", Value::from_u32(aux.width)),
            ("height", Value::from_u32(aux.height)),
            ("bit_depth", Value::from_u32(u32::from(aux.bit_depth))),
            ("urn", Value::string(&aux.urn)),
        ];
        if aux.is_depth()
            && file
                .as_ref()
                .is_none_or(|f| f.auxiliary_subtypes(aux.id).ok().flatten().is_some())
            && let Ok(Some(info)) = heifer::DepthInfo::read(&bytes, aux.id)
        {
            let mut depth = vec![(
                "representation",
                Value::string(info.representation.to_string()),
            )];
            if let Some(value) = info.z_near {
                push_f64(&mut depth, "z_near", value);
            }
            if let Some(value) = info.z_far {
                push_f64(&mut depth, "z_far", value);
            }
            if let Some(value) = info.d_min {
                push_f64(&mut depth, "d_min", value);
            }
            if let Some(value) = info.d_max {
                push_f64(&mut depth, "d_max", value);
            }
            if let Some(view) = info.disparity_reference_view {
                depth.push(("reference_view", Value::from_u32(view)));
            }
            aux_fields.push(("depth", Value::Object(depth)));
        }
        if aux.is_gain_map()
            && let Some(headroom) = headroom
        {
            push_f64(&mut aux_fields, "headroom", f64::from(headroom));
        }
        auxiliary.push(Value::Object(aux_fields));
    }
    fields.push(("auxiliary", Value::Array(auxiliary)));

    if let Some(exif) = exif.as_ref() {
        let mut camera = Vec::new();
        if let (Some(make), Some(model)) = (exif.make(), exif.model()) {
            camera.push(("make", Value::string(make)));
            camera.push(("model", Value::string(model)));
        }
        if let Some(date) = exif.date_time() {
            camera.push(("date_time", Value::string(date)));
        }
        if exif.has_gps() {
            camera.push(("gps", Value::Bool(true)));
        }
        if !camera.is_empty() {
            fields.push(("camera", Value::Object(camera)));
        }
    }

    if let Ok(regions) = heifer::read_regions(&bytes) {
        let mut listed = Vec::new();
        for region in &regions {
            let names = region
                .descriptions
                .iter()
                .map(|description| description.name.as_str())
                .filter(|name| !name.is_empty())
                .map(Value::string)
                .collect();
            listed.push(Value::object([
                ("count", Value::from_usize(region.regions.regions.len())),
                (
                    "reference_width",
                    Value::from_u32(region.regions.reference_width),
                ),
                (
                    "reference_height",
                    Value::from_u32(region.regions.reference_height),
                ),
                ("names", Value::Array(names)),
            ]));
        }
        if !listed.is_empty() {
            fields.push(("regions", Value::Array(listed)));
        }
    }

    let iptc_block = heifer::read_iptc(&bytes).ok().flatten();
    let has_iptc = iptc_block.is_some();
    if let Some(iptc) = iptc_block
        .as_deref()
        .and_then(|block| heifer::Iptc::parse(block).ok())
    {
        let mut iptc_fields = Vec::new();
        if let Some(caption) = iptc.caption() {
            iptc_fields.push(("caption", Value::string(caption)));
        }
        if let Some(by_line) = iptc.by_line() {
            iptc_fields.push(("by_line", Value::string(by_line)));
        }
        if let Some(city) = iptc.city() {
            iptc_fields.push(("city", Value::string(city)));
        }
        if let Some(country) = iptc.country() {
            iptc_fields.push(("country", Value::string(country)));
        }
        let keywords = iptc.keywords();
        if !keywords.is_empty() {
            iptc_fields.push((
                "keywords",
                Value::Array(keywords.into_iter().map(Value::string).collect()),
            ));
        }
        if !iptc_fields.is_empty() {
            fields.push(("iptc", Value::Object(iptc_fields)));
        }
    }

    let present: Vec<Value> = [
        (meta.exif.is_some(), "EXIF"),
        (meta.xmp.is_some(), "XMP"),
        (meta.icc_profile.is_some(), "ICC"),
        (has_iptc, "IPTC"),
    ]
    .into_iter()
    .filter(|(present, _)| *present)
    .map(|(_, name)| Value::string(name))
    .collect();
    if !present.is_empty() {
        fields.push(("metadata", Value::Array(present)));
    }
    if let Some(seq) = sequence {
        fields.push(("sequence", sequence_json(&seq)));
    }
    Ok(Value::Object(fields))
}

/// `--frames` to a GIF or APNG output: one animated file, played in a loop.
fn write_animation(input: &Path, output: &Path, args: &Args, apng: bool) -> Result<(), String> {
    if output.exists() && !args.force {
        return Err(format!(
            "{} exists (use --force to overwrite)",
            output.display()
        ));
    }
    check_animation(args)?;
    let start = Instant::now();
    let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
    let (count, frames) = heifer_frames(bytes)?;
    let (partial, mut writer) = Partial::create(output)?;
    if apng {
        write_apng(&mut writer, frames, count)?;
    } else {
        let mut encoder = image::codecs::gif::GifEncoder::new_with_speed(&mut writer, 10);
        encoder
            .set_repeat(image::codecs::gif::Repeat::Infinite)
            .and_then(|()| encoder.try_encode_frames(frames))
            .map_err(|e| e.to_string())?;
    }
    std::io::Write::flush(&mut writer).map_err(|e| e.to_string())?;
    drop(writer);
    partial.publish(output)?;
    let size = std::fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    println!(
        "{} → {} ({count} frames, {}, {:.2?})",
        input.display(),
        output.display(),
        human(size),
        start.elapsed()
    );
    Ok(())
}

/// A delay in milliseconds as the fraction of a second that APNG holds: thousandths if they fit in
/// 16 bits, otherwise the closest one.
fn apng_delay(ms: f64) -> Result<(u16, u16), String> {
    const MOST: f64 = u16::MAX as f64;
    if ms <= MOST {
        return Ok((ms as u16, 1000));
    }
    let error = |(numer, denom): &(f64, f64)| (numer / denom * 1000.0 - ms).abs();
    let fractions = (1..1000).map(|denom| {
        let denom = f64::from(denom);
        ((ms * denom / 1000.0).round(), denom)
    });
    fractions
        .filter(|&(numer, _)| numer <= MOST)
        .min_by(|a, b| error(a).total_cmp(&error(b)))
        .map(|(numer, denom)| (numer as u16, denom as u16))
        .ok_or_else(|| "APNG holds no delay above 65,535 seconds".into())
}

/// Writes animated PNG frames (RGBA 8-bit), each with its own delay, played in a loop.
fn write_apng(
    writer: impl std::io::Write,
    frames: image::Frames<'_>,
    count: usize,
) -> Result<(), String> {
    let mut frames = frames.peekable();
    let (width, height) = match frames.peek() {
        Some(Ok(f)) => f.buffer().dimensions(),
        Some(Err(_)) => {
            return Err(match frames.next() {
                Some(Err(e)) => e.to_string(),
                _ => unreachable!("peeked an error"),
            });
        }
        None => return Err("the sequence has no frame".into()),
    };
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let num_frames = u32::try_from(count).map_err(|_| "too many frames")?;
    encoder
        .set_animated(num_frames, 0)
        .map_err(|e| e.to_string())?;
    let mut png = encoder.write_header().map_err(|e| e.to_string())?;
    for frame in frames {
        let frame = frame.map_err(|e| e.to_string())?;
        let (numer, denom) = frame.delay().numer_denom_ms();
        let (numer, denom) = apng_delay((f64::from(numer) / f64::from(denom)).round())?;
        png.set_frame_delay(numer, denom)
            .map_err(|e| e.to_string())?;
        png.write_image_data(frame.buffer().as_raw())
            .map_err(|e| e.to_string())?;
    }
    png.finish().map_err(|e| e.to_string())
}

/// The lines printed by `heifer info`, kept separate so that tests can read them.
fn info_lines(input: &Path) -> Result<Vec<String>, String> {
    let bytes = std::fs::read(input).map_err(|e| e.to_string())?;
    let mut lines = vec![input.display().to_string()];
    let (webp, tiff) = (is_webp_data(&bytes), is_tiff_data(&bytes));
    if !webp && !tiff && !bytes.get(4..8).is_some_and(|b| b == b"ftyp") {
        let (image, _, _) = read(input)?;
        lines.push(format!(
            "  {}×{}, {:?}",
            image.width(),
            image.height(),
            image.color()
        ));
        return Ok(lines);
    }
    let sequence = heifer::read_sequence(&bytes).ok().flatten();
    let sequence_line = sequence.as_ref().map(|seq| {
        let keyframes = seq.frames.iter().filter(|f| f.keyframe).count();
        format!(
            "  image sequence: {} frames {}×{}, {:.2} s, {keyframes} keyframes",
            seq.frames.len(),
            seq.width,
            seq.height,
            seq.duration()
        )
    });
    let file = match heifer::HeifFile::parse(&bytes) {
        Ok(file) => Some(file),
        Err(_) if webp || tiff => None,
        // A sequence without a still image.
        Err(_) if sequence_line.is_some() => {
            lines.extend(sequence_line);
            return Ok(lines);
        }
        Err(e) => return Err(e.to_string()),
    };
    let image = heifer::read_info(&bytes).map_err(|e| e.to_string())?;
    let (width, height) = upright_size(&image, &bytes);
    let layout = match file.as_ref().and_then(|f| f.grid(f.primary_id).ok()) {
        Some(g) => format!("grid of {}×{} tiles", g.columns, g.rows),
        None => format!("single `{}` image", image.item_type.to_string().trim_end()),
    };
    lines.push(format!(
        "  {}×{}, {}-bit{}, {layout}, {}",
        width,
        height,
        image.bit_depth,
        if image.has_alpha { ", alpha" } else { "" },
        human(bytes.len() as u64)
    ));
    for (w, h) in file.iter().flat_map(thumbnail_sizes) {
        lines.push(format!("  thumbnail {w}×{h}"));
    }
    let meta = heifer::read_metadata(&bytes).map_err(|e| e.to_string())?;
    let exif = meta.exif_fields();
    let headroom = exif.as_ref().and_then(|exif| exif.apple_hdr_headroom());
    for aux in heifer::auxiliary_images(&bytes).unwrap_or_default() {
        let size = if aux.width == 0 || aux.height == 0 {
            "unknown size".to_string()
        } else {
            format!("{}×{}", aux.width, aux.height)
        };
        lines.push(format!(
            "  {} {}, {}-bit, {}",
            auxiliary_kind(&aux),
            size,
            aux.bit_depth,
            aux.urn
        ));
        if aux.is_depth()
            && file
                .as_ref()
                .is_none_or(|f| f.auxiliary_subtypes(aux.id).ok().flatten().is_some())
            && let Ok(Some(info)) = heifer::DepthInfo::read(&bytes, aux.id)
        {
            let mut parts = Vec::new();
            if let Some(value) = info.z_near {
                parts.push(format!("z-near {value:.6}"));
            }
            if let Some(value) = info.z_far {
                parts.push(format!("z-far {value:.6}"));
            }
            if let Some(value) = info.d_min {
                parts.push(format!("d-min {value:.6}"));
            }
            if let Some(value) = info.d_max {
                parts.push(format!("d-max {value:.6}"));
            }
            parts.push(info.representation.to_string());
            if let Some(view) = info.disparity_reference_view {
                parts.push(format!("reference view {view}"));
            }
            lines.push(format!("    depth metadata: {}", parts.join(", ")));
        }
        if aux.is_gain_map()
            && let Some(headroom) = headroom
        {
            lines.push(format!("    gain map metadata: headroom {headroom:.1}×"));
        }
    }
    if let Some(exif) = exif {
        let mut parts = Vec::new();
        if let (Some(make), Some(model)) = (exif.make(), exif.model()) {
            parts.push(format!("{make} {model}"));
        }
        if let Some(date) = exif.date_time() {
            parts.push(date.to_string());
        }
        if exif.has_gps() {
            parts.push("GPS position".into());
        }
        if !parts.is_empty() {
            lines.push(format!("  {}", parts.join(" · ")));
        }
    }
    if let Ok(regions) = heifer::read_regions(&bytes) {
        for r in &regions {
            let names: Vec<&str> = r
                .descriptions
                .iter()
                .map(|d| d.name.as_str())
                .filter(|n| !n.is_empty())
                .collect();
            let count = r.regions.regions.len();
            lines.push(format!(
                "  regions: {count} region{} on {}×{}{}",
                if count == 1 { "" } else { "s" },
                r.regions.reference_width,
                r.regions.reference_height,
                if names.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", names.join(", "))
                }
            ));
        }
    }
    let iptc_block = heifer::read_iptc(&bytes).ok().flatten();
    let has_iptc = iptc_block.is_some();
    if let Some(iptc) = iptc_block
        .as_deref()
        .and_then(|b| heifer::Iptc::parse(b).ok())
    {
        let mut parts = Vec::new();
        if let Some(caption) = iptc.caption() {
            parts.push(format!("\"{caption}\""));
        }
        if let Some(by) = iptc.by_line() {
            parts.push(format!("by {by}"));
        }
        let place: Vec<String> = [iptc.city(), iptc.country()]
            .into_iter()
            .flatten()
            .collect();
        if !place.is_empty() {
            parts.push(place.join(", "));
        }
        let keywords = iptc.keywords();
        if !keywords.is_empty() {
            parts.push(format!("keywords: {}", keywords.join(", ")));
        }
        if !parts.is_empty() {
            lines.push(format!("  IPTC: {}", parts.join(" · ")));
        }
    }
    let present: Vec<&str> = [
        (meta.exif.is_some(), "EXIF"),
        (meta.xmp.is_some(), "XMP"),
        (meta.icc_profile.is_some(), "ICC profile"),
        (has_iptc, "IPTC"),
    ]
    .into_iter()
    .filter_map(|(has, name)| has.then_some(name))
    .collect();
    if !present.is_empty() {
        lines.push(format!("  metadata: {}", present.join(", ")));
    }
    lines.extend(sequence_line);
    Ok(lines)
}

fn human(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.0} KB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn parse(s: &str) -> Result<Option<Args>, String> {
        parse_args(s.split_whitespace().map(String::from))
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures")
            .join(name)
    }

    /// A unique folder under the system temporary directory, removed by the caller.
    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("heifer-cli-{}-{tag}-{number}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn single_conversion() {
        let a = parse("in.heic out.jpg -q 70").unwrap().unwrap();
        assert_eq!(a.inputs, [PathBuf::from("in.heic")]);
        assert_eq!(a.output, Some(PathBuf::from("out.jpg")));
        assert_eq!(a.quality, Some(70));
    }

    #[test]
    fn batch_conversion() {
        let a = parse("a.heic b.heic c.heic --to .JPG -o out")
            .unwrap()
            .unwrap();
        assert_eq!(a.inputs.len(), 3);
        assert_eq!(a.to.as_deref(), Some("jpg"));
        assert_eq!(
            output_path(Path::new("x/a.heic"), &a).ok(),
            Some(PathBuf::from("out/a.jpg"))
        );
        let a = parse("dir/a.heic --to png").unwrap().unwrap();
        assert_eq!(
            output_path(&a.inputs[0], &a).ok(),
            Some(PathBuf::from("dir/a.png"))
        );
        // Only the extension is replaced, not every part after a dot.
        assert_eq!(
            output_path(Path::new("photo.edit.heic"), &a).ok(),
            Some(PathBuf::from("photo.edit.png"))
        );
    }

    #[test]
    fn matches_filename_only() {
        for (pattern, name, matches) in [
            ("*.heic", "trip.heic", true),
            ("a*b?c", "abbéc", true),
            ("a*b?c", "abééc", false),
            ("?*.png", ".png", false),
            ("*.HEIC", "trip.heic", cfg!(windows)),
            ("É*", "éclair", cfg!(windows)),
            ("a***", "a", true),
        ] {
            assert_eq!(matches_name(pattern, name), matches, "{pattern}: {name}");
        }
    }

    #[test]
    fn expand_patterns_and_folders() {
        let dir = temp_dir("expand");
        for name in ["b.heic", "a.AVIF", "c.png", "._x.heic"] {
            std::fs::write(dir.join(name), []).unwrap();
        }
        std::fs::create_dir(dir.join("nested.heic")).unwrap();
        std::fs::write(dir.join("nested.heic/hidden.heic"), []).unwrap();

        let parse_paths = |paths: &[PathBuf]| {
            parse_args(paths.iter().map(|p| p.to_str().unwrap().to_owned()))
                .unwrap()
                .unwrap()
        };
        let jpg_args = [dir.clone(), "--to".into(), "jpg".into()];
        assert_eq!(
            parse_paths(&jpg_args).inputs,
            [dir.join("a.AVIF"), dir.join("b.heic")]
        );
        let glob_args = [dir.join("?.*"), "out.heics".into()];
        assert_eq!(
            parse_paths(&glob_args).inputs,
            [dir.join("a.AVIF"), dir.join("b.heic"), dir.join("c.png")]
        );
        for pattern in ["*.heic", "?*.heic"] {
            let args = [dir.join(pattern), "--to".into(), "jpg".into()];
            assert_eq!(parse_paths(&args).inputs, [dir.join("b.heic")]);
        }
        let hidden = dir.join("._x.heic");
        let dot_glob_args = [dir.join(".*.heic"), "--to".into(), "jpg".into()];
        assert_eq!(
            parse_paths(&dot_glob_args).inputs.as_slice(),
            std::slice::from_ref(&hidden)
        );
        let hidden_args = [hidden.clone(), "--to".into(), "jpg".into()];
        assert_eq!(parse_paths(&hidden_args).inputs, [hidden]);
        let missing = dir.join("*.tif");
        assert_eq!(
            expand_inputs(vec![missing.clone()], Some("jpg")).unwrap_err(),
            format!("no file matches {}", missing.display())
        );
        assert!(
            parse_args([dir.join("?.*").to_str().unwrap(), "out.jpg"].map(str::to_owned)).is_err()
        );
        #[cfg(unix)]
        {
            let literal = dir.join("?.heic");
            std::fs::write(&literal, []).unwrap();
            assert_eq!(
                expand_inputs(vec![literal.clone()], Some("jpg")).unwrap(),
                [literal]
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn heic_coding_modes() {
        let format = |s: &str| parse(s).unwrap().unwrap().format;
        assert_eq!(
            format("a.png b.heic --format 444"),
            Some(EncodeFormat::Ycbcr444)
        );
        assert_eq!(
            format("a.png b.heic --format 4:4:4"),
            Some(EncodeFormat::Ycbcr444)
        );
        assert_eq!(
            format("a.png b.heic --format lossless"),
            Some(EncodeFormat::Lossless)
        );
        assert_eq!(
            format("a.png b.heic --lossless"),
            Some(EncodeFormat::Lossless)
        );
        assert_eq!(format("a.png b.heic"), None, "the default stays 4:2:0");
        assert_eq!(
            format("a.png b.heic --format 4:2:2"),
            Some(EncodeFormat::Ycbcr422)
        );
        assert!(parse("a.png b.heic --format 411").is_err());
        assert!(parse("a.png b.heic --format 444 --lossless").is_err());

        let args = parse("a.png b.heic --lossless").unwrap().unwrap();
        assert!(check_heic_only(&args, Path::new("b.heic")).is_ok());
        assert!(check_heic_only(&args, Path::new("b.png")).is_err());
    }

    #[test]
    fn max_size() {
        assert_eq!(parse_size("500K"), Ok(500_000));
        assert_eq!(parse_size("2mb"), Ok(2_000_000));
        assert_eq!(parse_size("1.5M"), Ok(1_500_000));
        assert_eq!(parse_size("1234"), Ok(1234));
        for bad in ["", "0", "-5K", "abc", "K"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        let args = parse("a.png b.heic --max-size 300K").unwrap().unwrap();
        assert_eq!(args.max_size, Some(300_000));
        assert!(check_heic_only(&args, Path::new("b.heic")).is_ok());
        assert!(check_heic_only(&args, Path::new("b.png")).is_err());
        let both = parse("a.png b.heic -s 300K -q 50").unwrap().unwrap();
        assert!(check_heic_only(&both, Path::new("b.heic")).is_err());
        let lossless = parse("a.png b.heic -s 300K --lossless").unwrap().unwrap();
        assert!(check_heic_only(&lossless, Path::new("b.heic")).is_err());
    }

    #[test]
    fn info_and_errors() {
        let info = parse("info --json a.heic b.avif").unwrap().unwrap();
        assert!(info.info && info.json);
        assert_eq!(info.inputs.len(), 2);
        assert!(parse("info a.heic b.heic").unwrap().unwrap().info);
        assert!(parse("a.png b.jpg --json").is_err());
        assert!(parse("--json").is_err());
        assert_eq!(parse("").unwrap(), None);
        assert_eq!(parse("--help").unwrap(), None);
        assert!(parse("a.heic").is_err());
        assert!(parse("a b c").is_err());
        assert!(parse("a b -q 101").is_err());
        assert!(parse("a b --bogus").is_err());
    }

    #[test]
    fn auxiliary_flags_are_parsed() {
        let all = parse("in.heic out.png --aux").unwrap().unwrap();
        assert!(all.aux && !all.depth && !all.gain_map);
        assert!(all.wants_aux());
        let depth = parse("in.heic out.png --depth").unwrap().unwrap();
        assert!(depth.depth && !depth.aux && depth.wants_aux());
        let gain = parse("in.heic out.png --gain-map").unwrap().unwrap();
        assert!(gain.gain_map && !gain.aux && gain.wants_aux());
        assert!(!parse("in.heic out.png").unwrap().unwrap().wants_aux());
    }

    /// A 8×8 HEIC with no auxiliary image, and one whose grid carries an Apple gain map.
    fn gain_map_file() -> Vec<u8> {
        use heifer_isobmff::boxes::HevcConfig;
        use heifer_isobmff::writer::{HeifWriter, ImageSpec};
        let mut writer = HeifWriter::new();
        let config = HevcConfig::new(1, 90, 1, 8, Vec::new());
        let image = writer.add_image(&ImageSpec::new(8, 8, config.clone(), &[vec![1; 9]]));
        let map_tile = writer.add_image(&ImageSpec::new(8, 8, config, &[vec![1; 9]]));
        let map = writer.add_grid(1, 1, 8, 8, &[map_tile], None, Some(heifer::APPLE_GAIN_MAP));
        writer.add_reference(*b"auxl", map, &[image]);
        writer.set_primary(image);
        writer.finish()
    }

    /// A 1×2 primary grid of `hvc1` tiles, with an ICC profile on the grid item.
    fn primary_grid_file() -> Vec<u8> {
        use heifer_isobmff::boxes::HevcConfig;
        use heifer_isobmff::writer::{HeifWriter, ImageSpec};
        let mut writer = HeifWriter::new();
        let config = HevcConfig::new(1, 90, 1, 8, Vec::new());
        let left = writer.add_image(&ImageSpec::new(8, 8, config.clone(), &[vec![1; 9]]));
        let right = writer.add_image(&ImageSpec::new(8, 8, config, &[vec![1; 9]]));
        let grid = writer.add_grid(1, 2, 16, 8, &[left, right], None, None);
        writer.add_icc_profile(grid, b"prof");
        writer.finish()
    }

    #[test]
    fn info_json_distinguishes_a_gain_map_from_a_plain_image() {
        let plain = heifer::encode_rgb8(
            8,
            8,
            &[0; 8 * 8 * 3],
            &heifer::EncodeOptions::new()
                .with_speed(heifer::EncodeSpeed::Fast)
                .with_quality(40),
        )
        .unwrap();
        let dir = temp_dir("info-json");
        let plain_path = dir.join("plain.heic");
        let gain_path = dir.join("gain.heic");
        std::fs::write(&plain_path, plain).unwrap();
        std::fs::write(&gain_path, gain_map_file()).unwrap();

        let plain_json = file_json(&plain_path).unwrap().render();
        let gain_json = file_json(&gain_path).unwrap().render();
        assert!(
            !plain_json.contains("HDR gain map"),
            "plain image reported a gain map: {plain_json}"
        );
        assert!(plain_json.contains("\"auxiliary\":[]"), "{plain_json}");
        assert!(plain_json.contains("\"codec\":\"hvc1\""), "{plain_json}");
        assert!(!plain_json.contains("\"grid\""), "{plain_json}");
        assert!(!plain_json.contains("\"layout\""), "{plain_json}");
        assert!(
            gain_json.contains("\"kind\":\"HDR gain map\""),
            "{gain_json}"
        );
        assert!(gain_json.contains(heifer::APPLE_GAIN_MAP), "{gain_json}");
        assert!(gain_json.contains("\"codec\":\"hvc1\""), "{gain_json}");
        assert!(
            !gain_json.contains("\"grid\""),
            "an auxiliary grid is not the primary layout: {gain_json}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn info_json_reports_codec_and_grid() {
        let dir = temp_dir("info-json-grid");
        let path = dir.join("grid.heic");
        std::fs::write(&path, primary_grid_file()).unwrap();
        let json = file_json(&path).unwrap().render();
        assert!(json.contains("\"codec\":\"hvc1\""), "{json}");
        assert!(
            json.contains("\"grid\":{\"columns\":2,\"rows\":1}"),
            "{json}"
        );
        assert!(!json.contains("\"layout\""), "{json}");
        assert!(json.contains("\"metadata\":[\"ICC\"]"), "{json}");
        assert!(!json.contains("ICC profile"), "{json}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn info_describes_a_portrait() {
        let path = fixture("real/heif_other__pug.heic");
        if !path.exists() {
            eprintln!("skipping: {} not found", path.display());
            return;
        }
        let lines = info_lines(&path).unwrap();
        let joined = lines.join("\n");
        assert!(
            joined.contains("depth map 768×576, 8-bit, urn:mpeg:hevc:2015:auxid:2"),
            "{joined}"
        );
        assert!(
            joined.contains("d-min 1.498047") && joined.contains("d-max 4.382812"),
            "{joined}"
        );
        assert!(joined.contains("uniform disparity"), "{joined}");
        assert!(joined.contains("reference view 0"), "{joined}");
        assert!(
            joined
                .contains("HDR gain map 2016×1512, 8-bit, urn:com:apple:photo:2020:aux:hdrgainmap"),
            "{joined}"
        );
    }

    #[test]
    fn info_describes_an_unci_depth_map() {
        let path = fixture("real/heif_special__unsupported_depth_image.heic");
        if !path.exists() {
            eprintln!("skipping: {} not found", path.display());
            return;
        }
        let lines = info_lines(&path).unwrap();
        let joined = lines.join("\n");
        assert!(
            joined.contains("depth map 64×32, 8-bit, urn:mpeg:hevc:2015:auxid:2"),
            "{joined}"
        );
        assert!(!joined.contains("depth metadata"), "{joined}");
    }

    #[test]
    fn info_reports_iptc() {
        let path = fixture("real/heif_other__L_exif_xmp_iptc.heic");
        if !path.exists() {
            eprintln!("skipping: {} not found", path.display());
            return;
        }
        let lines = info_lines(&path).unwrap();
        let joined = lines.join("\n");
        assert!(joined.contains("metadata: EXIF, XMP, IPTC"), "{joined}");
        assert!(
            joined.contains("IPTC: Budapest, Hungary · keywords: HvK, 2006"),
            "{joined}"
        );
    }

    #[test]
    fn extracts_every_auxiliary_image() {
        let path = fixture("real/heif_other__pug.heic");
        if !path.exists() {
            eprintln!("skipping: {} not found", path.display());
            return;
        }
        let bytes = std::fs::read(&path).unwrap();
        let dir = temp_dir("aux");
        let output = dir.join("photo.png");
        let mut args = parse("in.heic out.png --aux").unwrap().unwrap();
        write_auxiliary(&output, &bytes, &args).unwrap();

        let depth = dir.join("photo.depth.png");
        let gain = dir.join("photo.gain-map.png");
        assert!(depth.exists() && gain.exists());
        let depth_image = image::open(&depth).unwrap();
        assert_eq!((depth_image.width(), depth_image.height()), (768, 576));
        assert_eq!(depth_image.color(), image::ColorType::L8);
        let gain_image = image::open(&gain).unwrap();
        assert_eq!((gain_image.width(), gain_image.height()), (2016, 1512));
        assert_eq!(gain_image.color(), image::ColorType::L8);

        // Existing files are kept unless --force is given.
        let error = write_auxiliary(&output, &bytes, &args).unwrap_err();
        assert!(error.contains("exists"), "{error}");
        args.force = true;
        write_auxiliary(&output, &bytes, &args).unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_auxiliary_types_are_errors() {
        let unci = fixture("real/heif_special__unsupported_depth_image.heic");
        let alpha = fixture("alpha.heic");
        let plain = fixture("single_image.heic");
        if !unci.exists() || !alpha.exists() || !plain.exists() {
            eprintln!("skipping: fixtures not found");
            return;
        }
        let dir = temp_dir("missing");
        let output = dir.join("photo.png");

        let bytes = std::fs::read(&unci).unwrap();
        let args = parse("in.heic out.png --gain-map").unwrap().unwrap();
        let error = write_auxiliary(&output, &bytes, &args).unwrap_err();
        assert!(error.contains("no HDR gain map"), "{error}");

        let bytes = std::fs::read(&alpha).unwrap();
        let args = parse("in.heic out.png --depth").unwrap().unwrap();
        let error = write_auxiliary(&output, &bytes, &args).unwrap_err();
        assert!(error.contains("no depth map"), "{error}");

        // --aux alone is fine with a file that has no auxiliary image at all.
        let bytes = std::fs::read(&plain).unwrap();
        let args = parse("in.heic out.png --aux").unwrap().unwrap();
        assert!(write_auxiliary(&output, &bytes, &args).is_ok());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn widens_10_bit_auxiliary_images_to_16_bit_png() {
        let path = fixture("real/heif__RGBA_10__128x128.heif");
        if !path.exists() {
            eprintln!("skipping: {} not found", path.display());
            return;
        }
        let bytes = std::fs::read(&path).unwrap();
        let dir = temp_dir("alpha10");
        let output = dir.join("photo.png");
        let args = parse("in.heif out.png --aux").unwrap().unwrap();
        write_auxiliary(&output, &bytes, &args).unwrap();

        let alpha = image::open(dir.join("photo.alpha.png")).unwrap();
        assert_eq!(alpha.color(), image::ColorType::L16);
        assert_eq!((alpha.width(), alpha.height()), (128, 128));
        assert!(
            alpha.to_luma16().iter().any(|&value| value > 1023),
            "10-bit samples are widened to the 16-bit PNG range"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn auxiliary_output_requires_a_heif_input() {
        let dir = temp_dir("non-heif");
        let args = parse("in.png out.png --depth").unwrap().unwrap();
        let error = convert(&dir.join("in.png"), &dir.join("out.png"), &args).unwrap_err();
        assert!(
            error.contains("only be extracted from HEIC/HEIF"),
            "{error}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn avif_output_uses_the_av1_encoder() {
        let dir = temp_dir("avif");
        let input = dir.join("in.png");
        let mut png = image::RgbaImage::new(40, 30);
        for (x, y, p) in png.enumerate_pixels_mut() {
            *p = image::Rgba([
                (x * 6) as u8,
                (y * 8) as u8,
                90,
                if x < 20 { 255 } else { 128 },
            ]);
        }
        png.save(&input).unwrap();
        let output = dir.join("out.avif");
        let args = parse("in.png out.avif -q 90").unwrap().unwrap();
        convert(&input, &output, &args).unwrap();
        let bytes = std::fs::read(&output).unwrap();
        assert_eq!(&bytes[8..12], b"avif");
        let image = heifer::decode(&bytes).unwrap();
        assert_eq!((image.width, image.height, image.has_alpha), (40, 30, true));
        let args = parse("in.png out2.avif --format 444 --speed fast")
            .unwrap()
            .unwrap();
        convert(&input, &dir.join("out2.avif"), &args).unwrap();
        let bytes = std::fs::read(dir.join("out2.avif")).unwrap();
        assert_eq!(heifer::decode(&bytes).unwrap().width, 40);
        let args = parse("in.png out3.avif --format 422 --speed slow")
            .unwrap()
            .unwrap();
        convert(&input, &dir.join("out3.avif"), &args).unwrap();
        let bytes = std::fs::read(dir.join("out3.avif")).unwrap();
        assert_eq!(heifer::decode(&bytes).unwrap().width, 40);
        let args = parse("in.png out4.avif --lossless").unwrap().unwrap();
        convert(&input, &dir.join("out4.avif"), &args).unwrap();
        let bytes = std::fs::read(dir.join("out4.avif")).unwrap();
        let dec = heifer::decode(&bytes).unwrap();
        assert_eq!((dec.width, dec.height, dec.has_alpha), (40, 30, true));
        for (x, y, p) in png.enumerate_pixels() {
            let idx = (y as usize * 40 + x as usize) * 4;
            assert_eq!(
                &dec.data[idx..idx + 4],
                &[p[0] as u16, p[1] as u16, p[2] as u16, p[3] as u16]
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn bframes() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../heifer/tests/data/bframes.mp4")
    }

    #[test]
    fn frame_paths_are_numbered_after_the_output() {
        let out = Path::new("dir/burst.png");
        assert_eq!(frame_path(out, 0, 24), Path::new("dir/burst-001.png"));
        assert_eq!(frame_path(out, 23, 24), Path::new("dir/burst-024.png"));
        assert_eq!(frame_path(out, 0, 1200), Path::new("dir/burst-0001.png"));
        let args = parse("in.heics out.png --frames").unwrap().unwrap();
        assert!(args.frames);
    }

    #[test]
    fn frames_are_written_in_display_order() {
        let dir = temp_dir("frames");
        let out = dir.join("f.png");
        let args = parse("in out.png --frames").unwrap().unwrap();
        write_frames(&bframes(), &out, &args).unwrap();
        // The brightness of the test stream grows with the display index.
        let means: Vec<f64> = (0..24)
            .map(|i| {
                let image = image::open(frame_path(&out, i, 24)).unwrap().to_luma8();
                image.pixels().map(|p| f64::from(p.0[0])).sum::<f64>() / f64::from(128 * 96)
            })
            .collect();
        assert!(means.windows(2).all(|m| m[1] > m[0] + 3.0), "{means:?}");
        assert!(!frame_path(&out, 24, 24).exists());
        // Existing frames are not overwritten without --force.
        let err = write_frames(&bframes(), &out, &args).unwrap_err();
        assert!(err.contains("exists"), "{err}");
        let forced = parse("in out.png --frames -f").unwrap().unwrap();
        write_frames(&bframes(), &out, &forced).unwrap();
        // Frames are images, not HEIC.
        let err = write_frames(&bframes(), &dir.join("f.heic"), &args).unwrap_err();
        assert!(err.contains("--frames"), "{err}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sequences_are_reported() {
        assert_eq!(sequence_frames(&bframes()), Some(24));
        let lines = info_lines(&bframes()).unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("image sequence: 24 frames 128×96, 0.96 s, 2 keyframes")),
            "{lines:?}"
        );
        // A file with only a sequence points to --frames.
        let dir = temp_dir("seq-only");
        let args = parse("in out.png").unwrap().unwrap();
        let err = convert(&bframes(), &dir.join("x.png"), &args).unwrap_err();
        assert!(err.contains("use --frames"), "{err}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn animations_keep_every_frame_and_delay() {
        use image::AnimationDecoder;
        let dir = temp_dir("anim");
        let args = parse("in out.gif --frames").unwrap().unwrap();
        let gif = dir.join("a.gif");
        write_frames(&bframes(), &gif, &args).unwrap();
        let file = std::io::BufReader::new(std::fs::File::open(&gif).unwrap());
        let frames = image::codecs::gif::GifDecoder::new(file)
            .unwrap()
            .into_frames()
            .collect_frames()
            .unwrap();
        assert_eq!(frames.len(), 24);
        assert!(frames.iter().all(|f| f.delay().numer_denom_ms() == (40, 1)));

        let apng = dir.join("a.apng");
        write_frames(&bframes(), &apng, &args).unwrap();
        let file = std::io::BufReader::new(std::fs::File::open(&apng).unwrap());
        let frames = image::codecs::png::PngDecoder::new(file)
            .unwrap()
            .apng()
            .unwrap()
            .into_frames()
            .collect_frames()
            .unwrap();
        assert_eq!(frames.len(), 24);
        assert!(frames.iter().all(|f| f.delay().numer_denom_ms() == (40, 1)));
        // Lossless: the same pixels as the decoder's frames.
        let own: Vec<heifer::Image> = heifer::decode_sequence(&std::fs::read(bframes()).unwrap())
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(frames[7].buffer().as_raw(), &own[7].to_rgba8());

        // No overwrite without --force, and no partial file left behind.
        let err = write_frames(&bframes(), &gif, &args).unwrap_err();
        assert!(err.contains("exists"), "{err}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn long_apng_delays_are_kept() {
        assert_eq!(apng_delay(40.0), Ok((40, 1000)));
        assert_eq!(apng_delay(65_535.0), Ok((65_535, 1000)));
        assert_eq!(apng_delay(65_536.0), Ok((8192, 125)));
        assert_eq!(apng_delay(100_000.0), Ok((100, 1)));
        assert_eq!(apng_delay(65_535_000.0), Ok((65_535, 1)));
        assert!(apng_delay(65_536_000.0).is_err());
    }

    #[test]
    fn animations_become_heif_sequences() {
        let dir = temp_dir("heics");
        let out = dir.join("a.heics");
        let args = parse("in out.heics -q 85").unwrap().unwrap();
        write_sequence(&bframes(), &out, &args).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        let seq = heifer::read_sequence(&bytes).unwrap().unwrap();
        assert_eq!((seq.width, seq.height, seq.frames.len()), (128, 96, 24));
        assert!(seq.frames.iter().all(|f| (f.duration - 0.04).abs() < 1e-9));
        // One keyframe every 30 frames: the first of 24; P pictures after it.
        let keys: Vec<usize> = (0..24).filter(|&i| seq.frames[i].keyframe).collect();
        assert_eq!(keys, [0]);
        // The brightness of the test stream grows with the display index: still in order.
        let means: Vec<f64> = heifer::decode_sequence(&bytes)
            .unwrap()
            .map(|f| {
                let f = f.unwrap();
                f.data.chunks_exact(4).map(|p| f64::from(p[1])).sum::<f64>() / f64::from(128 * 96)
            })
            .collect();
        assert!(means.windows(2).all(|m| m[1] > m[0] + 3.0), "{means:?}");
        // No overwrite without --force; a still image is not an animation.
        assert!(
            write_sequence(&bframes(), &out, &args)
                .unwrap_err()
                .contains("exists")
        );
        let still = fixture("single_image.heic");
        if still.exists() {
            let err = write_sequence(&still, &dir.join("b.heics"), &args).unwrap_err();
            assert!(err.contains("not an animation"), "{err}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn transparent_animations_keep_alpha_and_max_size() {
        use image::{Delay, Frame, RgbaImage};
        let dir = temp_dir("heics-alpha");
        let apng = dir.join("alpha.apng");
        let (w, h) = (96u32, 64u32);
        let mut frames = Vec::new();
        for n in 0..4u8 {
            let img = RgbaImage::from_fn(w, h, |x, y| {
                let a = if x < w / 2 { 80 + n * 40 } else { 255 };
                let r = (128.0 + 90.0 * (f64::from(x + u32::from(n) * 4) / 7.0).sin()) as u8;
                let g = (128.0 + 90.0 * (f64::from(y + u32::from(n) * 3) / 5.0).cos()) as u8;
                image::Rgba([r, g, ((x * 3 + y * 5) % 250) as u8, a])
            });
            frames.push(Frame::from_parts(
                img,
                0,
                0,
                Delay::from_numer_denom_ms(50, 1),
            ));
        }
        {
            let f = std::fs::File::create(&apng).unwrap();
            let mut w_png = png::Encoder::new(f, w, h);
            w_png.set_color(png::ColorType::Rgba);
            w_png.set_depth(png::BitDepth::Eight);
            w_png.set_animated(4, 0).unwrap();
            w_png.set_frame_delay(50, 1000).unwrap();
            let mut writer = w_png.write_header().unwrap();
            for frame in &frames {
                writer.write_image_data(frame.buffer().as_raw()).unwrap();
            }
        }
        let out = dir.join("out.heics");
        let args = parse("in out.heics -q 95").unwrap().unwrap();
        write_sequence(&apng, &out, &args).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        let decoded: Vec<heifer::Image> = heifer::decode_sequence(&bytes)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(decoded.len(), 4);
        assert!(decoded.iter().all(|img| img.has_alpha));
        assert!(decoded[0].data[3] < 130);
        assert_eq!(decoded[0].data[(w as usize / 2 * 4) + 3], 255);

        let small = dir.join("small.heics");
        let budget = bytes.len() * 3 / 4;
        let args = Args {
            max_size: Some(budget),
            ..parse("in small.heics").unwrap().unwrap()
        };
        write_sequence(&apng, &small, &args).unwrap();
        assert!(std::fs::read(&small).unwrap().len() <= budget);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sequence_cli_options_parse_and_validate() {
        let a = parse("f1.png f2.png f3.png out.heics --speed fast --keyframe-interval 12 --b-frames 3 --fps 30 --format 444")
            .unwrap()
            .unwrap();
        assert_eq!(
            a.inputs,
            [
                PathBuf::from("f1.png"),
                PathBuf::from("f2.png"),
                PathBuf::from("f3.png")
            ]
        );
        assert_eq!(a.output, Some(PathBuf::from("out.heics")));
        assert_eq!(a.speed, Some(EncodeSpeed::Fast));
        assert_eq!(a.keyframe_interval, Some(12));
        assert_eq!(a.b_frames, Some(3));
        assert_eq!(a.fps, Some(30.0));
        assert_eq!(a.format, Some(EncodeFormat::Ycbcr444));

        assert!(parse("a.png b.png out.heics --speed turbo").is_err());
        assert!(parse("a.png b.png out.heics --keyframe-interval 0").is_err());
        assert!(parse("a.png b.png out.heics --b-frames -1").is_err());
        assert!(parse("a.png b.png out.heics --fps 0").is_err());
        assert!(parse("a.png b.png out.heic").is_err());
        assert!(check_heic_only(&a, Path::new("out.heic")).is_err());
        let speed_only = parse("a.png b.jpg --speed slow").unwrap().unwrap();
        assert!(check_heic_only(&speed_only, Path::new("b.jpg")).is_err());
    }

    #[test]
    fn still_images_combine_into_heics_with_formats_and_options() {
        use image::{ImageBuffer, Rgb, RgbImage};
        let dir = temp_dir("heics-multi");
        let (w, h) = (48u32, 32u32);
        let mut paths = Vec::new();
        let mut expected_rgb = Vec::new();
        for n in 0..4u8 {
            let p = dir.join(format!("frame-{n}.png"));
            let img: RgbImage = ImageBuffer::from_fn(w, h, |x, y| {
                Rgb([
                    ((x * 5 + u32::from(n) * 9) % 256) as u8,
                    ((y * 7 + u32::from(n) * 6) % 256) as u8,
                    (((x ^ y) * 11) % 256) as u8,
                ])
            });
            img.save(&p).unwrap();
            expected_rgb.push(img.into_raw());
            paths.push(p);
        }
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();

        // Lossless 4:4:4 GBR with hierarchical options and custom FPS / keyframe interval.
        let out_lossless = dir.join("lossless.heics");
        let args = parse(
            "a b out.heics --lossless --speed fast --keyframe-interval 2 --b-frames 0 --fps 20",
        )
        .unwrap()
        .unwrap();
        write_sequence_paths(&refs, &out_lossless, &args).unwrap();
        let bytes = std::fs::read(&out_lossless).unwrap();
        let seq = heifer::read_sequence(&bytes).unwrap().unwrap();
        assert_eq!(seq.frames.len(), 4);
        assert!(seq.frames.iter().all(|f| (f.duration - 0.05).abs() < 1e-3));
        assert_eq!(
            (0..4)
                .filter(|&i| seq.frames[i].keyframe)
                .collect::<Vec<_>>(),
            [0, 2]
        );
        let decoded: Vec<heifer::Image> = heifer::decode_sequence(&bytes)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (idx, (exp, dec)) in expected_rgb.iter().zip(&decoded).enumerate() {
            let rgb: Vec<u8> = dec
                .to_rgba8()
                .chunks_exact(4)
                .flat_map(|p| [p[0], p[1], p[2]])
                .collect();
            assert_eq!(&rgb, exp, "lossless multi-input frame {idx} differed");
        }

        // Lossy 4:2:2 with B-frames works too.
        let out_422 = dir.join("y422.heics");
        let args_422 = parse("a b out.heics --format 422 --b-frames 3 --speed medium -q 85")
            .unwrap()
            .unwrap();
        write_sequence_paths(&refs, &out_422, &args_422).unwrap();
        let seq_422 = heifer::read_sequence(&std::fs::read(&out_422).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(seq_422.frames.len(), 4);

        // .avis AVIF sequence from PNG frames + --frames extraction + info.
        let out_avis = dir.join("anim.avis");
        let args_avis = parse("a b out.avis --speed fast --fps 10 -q 85")
            .unwrap()
            .unwrap();
        write_sequence_paths(&refs, &out_avis, &args_avis).unwrap();
        let avis_bytes = std::fs::read(&out_avis).unwrap();
        let avis_seq = heifer::read_sequence(&avis_bytes).unwrap().unwrap();
        assert_eq!(avis_seq.frames.len(), 4);
        assert!(
            avis_seq
                .frames
                .iter()
                .all(|f| (f.duration - 0.1).abs() < 1e-3)
        );
        assert!(info(&out_avis).is_ok());
        let extracted = dir.join("frame.png");
        let frames_args = parse("anim.avis frame.png --frames").unwrap().unwrap();
        convert(&out_avis, &extracted, &frames_args).unwrap();
        assert!(dir.join("frame-004.png").exists());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cli_1_2_0_options_and_remux_work() {
        let dir = temp_dir("cli_1_2_0");

        // Parse new flags.
        let r = parse("in.heic out.png --region 10,20,32,24 --color-space display-p3 --tone-map aces --strip-gps")
            .unwrap()
            .unwrap();
        assert_eq!(r.region, Some(Region::new(10, 20, 32, 24)));
        assert_eq!(r.color_space, Some(ColorSpace::DisplayP3));
        assert_eq!(r.tone_map, Some(ToneMapCurve::Aces));
        assert!(r.strip_gps);

        let remux_args = parse("remux in.heic out.heic --strip-gps --strip-xmp --strip-iptc")
            .unwrap()
            .unwrap();
        assert!(remux_args.remux);
        assert!(remux_args.strip_gps);
        assert!(remux_args.strip_xmp);
        assert!(remux_args.strip_iptc);

        let frame_args = parse("seq.heics out.png --frame 1").unwrap().unwrap();
        assert_eq!(frame_args.frame, Some(1));

        // Invalid region / tone-map / color-space are rejected.
        assert!(parse("a.heic b.png --region 1,2,0,4").is_err());
        assert!(parse("a.heic b.png --tone-map unknown").is_err());
        assert!(parse("a.heic b.png --color-space cmyk").is_err());

        // End-to-end remux --strip-gps / --strip-xmp / --strip-iptc on a generated HEIC.
        let src_img = heifer::Image::filled(128, 128, 8, [160, 120, 80, 255]);
        let meta = heifer::Metadata::new()
            .with_xmp(b"<x:xmpmeta/>".to_vec())
            .with_iptc(b"\x1c\x02\x19\x00\x04test".to_vec());
        let synth_bytes =
            heifer::encode_with_metadata(&src_img, &meta, &heifer::EncodeOptions::default())
                .unwrap();
        let synth_in = dir.join("synth.heic");
        std::fs::write(&synth_in, &synth_bytes).unwrap();

        let remux_out = dir.join("stripped.heic");
        remux_file(&synth_in, &remux_out, &remux_args).unwrap();
        let remux_meta = heifer::read_metadata(&std::fs::read(&remux_out).unwrap()).unwrap();
        assert!(remux_meta.xmp.is_none());
        assert!(remux_meta.iptc.is_none());

        // End-to-end --region on the generated HEIC.
        let roi_out = dir.join("roi.png");
        let roi_args = parse("synth.heic roi.png --region 16,16,64,48")
            .unwrap()
            .unwrap();
        convert(&synth_in, &roi_out, &roi_args).unwrap();
        let roi_img = image::open(&roi_out).unwrap();
        assert_eq!((roi_img.width(), roi_img.height()), (64, 48));

        // End-to-end --color-space display-p3 and --tone-map reinhard.
        let p3_out = dir.join("p3.png");
        let p3_args = parse("synth.heic p3.png --color-space display-p3 --tone-map reinhard")
            .unwrap()
            .unwrap();
        convert(&synth_in, &p3_out, &p3_args).unwrap();
        assert!(p3_out.exists());

        // End-to-end --frame 1 on a generated .heics sequence.
        let seq_in = dir.join("seq.heics");
        let f0 = dir.join("f0.png");
        let f1 = dir.join("f1.png");
        ImageBuffer::from_pixel(32, 32, Rgba([255u8, 0, 0, 255]))
            .save(&f0)
            .unwrap();
        ImageBuffer::from_pixel(32, 32, Rgba([0u8, 255, 0, 255]))
            .save(&f1)
            .unwrap();
        let enc_args = parse("f0.png f1.png seq.heics --fps 10").unwrap().unwrap();
        write_sequence_paths(&[f0.as_path(), f1.as_path()], &seq_in, &enc_args).unwrap();
        let single_out = dir.join("single.png");
        convert(&seq_in, &single_out, &frame_args).unwrap();
        let single_img = image::open(&single_out).unwrap().to_rgba8();
        assert!(single_img.get_pixel(16, 16)[1] > 180);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
