//! Bounded-memory preview decoding for large HEIC/HEIF photos.
//!
//! A 200 MP photo encoded as a grid of 512×512 tiles takes ~800 MB as a full RGBA8 canvas.
//! [`decode_preview_rgba8`] and [`decode_reader_preview_rgba8`](crate::decode_reader_preview_rgba8)
//! decode grid tiles straight into the downscaled preview buffer (applying `clap`, `irot` and
//! `imir` on the fly and skipping out-of-crop tiles), keeping memory bounded by the tile size
//! plus the preview rather than the full canvas — ideal for WebAssembly, photo
//! galleries, and upload servers.

use crate::control::ControlExt as _;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;

use crate::hevc::{DecodeOptions, DecodeWorkspace};
use heifer_isobmff::boxes::Property;
use heifer_isobmff::{FourCC, HeifFile, ItemId};

use crate::canvas::{Canvas, each};
use crate::color::ColorScratch;
use crate::{
    Damage, DecodeControl, Error, GridWorkspace, HevcConfigCache, Image, InGrid, MAX_DEPTH,
    MAX_PIXELS, Options, Sample, TileRows, alpha_is_aligned_cached, alpha_item_cached,
    attach_alpha_image, check_derived_graph, check_size, check_tiles, colour_for_inputs,
    damaged_pixel, decode_hvc1_rows, decode_item_controlled, decode_item_in, decode_plain_tile,
    fold_transforms, format, grid_tiles_cached, grid_transforms, hvc1_info_cached,
    item_has_alpha_inner, item_info_controlled, to_srgb_with_options_controlled, transforms,
    unpremultiply,
};

/// Rows of a tile that are converted at a time.
const TILE_ROWS: usize = 32;

/// Options for bounded-memory preview decoding ([`decode_preview_rgba8`] and
/// [`decode_reader_preview_rgba8`](crate::decode_reader_preview_rgba8)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PreviewOptions {
    /// Maximum width of the returned preview, in pixels (`0` = unbounded by width).
    pub max_width: u32,
    /// Maximum height of the returned preview, in pixels (`0` = unbounded by height).
    pub max_height: u32,
    /// Base decoding options: thread count, colour fallback, and pixel limit for each tile (or
    /// for non-grid images that must be decoded whole).
    pub decode: Options,
    /// Maximum full-canvas pixels accepted for a grid image (`0` = default 2^28 pixels).
    /// Because grid tiles are decoded straight into the preview buffer, peak memory scales with
    /// a tile plus the preview rather than this canvas limit.
    pub max_canvas_pixels: u64,
    /// Whether to convert the preview to sRGB (from embedded ICC or `nclx`), honouring
    /// [`Options::fallback_to_coded_color`]. Defaults to `true`.
    pub to_srgb: bool,
}

impl Default for PreviewOptions {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

impl PreviewOptions {
    /// Preview options targeting at most `max_width × max_height` pixels (preserving aspect ratio
    /// and never upscaling), with sRGB conversion enabled.
    pub const fn new(max_width: u32, max_height: u32) -> Self {
        Self {
            max_width,
            max_height,
            decode: Options::new(),
            max_canvas_pixels: 0,
            to_srgb: true,
        }
    }

    /// Sets [`decode`](Self::decode).
    #[must_use]
    pub const fn with_decode_options(mut self, decode: Options) -> Self {
        self.decode = decode;
        self
    }

    /// Sets [`max_canvas_pixels`](field@Self::max_canvas_pixels): `0` means the default limit (2^28).
    #[must_use]
    pub const fn with_max_canvas_pixels(mut self, max_canvas_pixels: u64) -> Self {
        self.max_canvas_pixels = max_canvas_pixels;
        self
    }

    /// Sets [`to_srgb`](Self::to_srgb).
    #[must_use]
    pub const fn with_to_srgb(mut self, to_srgb: bool) -> Self {
        self.to_srgb = to_srgb;
        self
    }

    fn max_canvas_pixels(&self) -> u64 {
        if self.max_canvas_pixels == 0 {
            MAX_PIXELS
        } else {
            self.max_canvas_pixels
        }
    }
}

/// Decodes the primary image of a HEIF/HEIC file into an 8-bit RGBA preview fitting within
/// `options.max_width × options.max_height` (preserving aspect ratio, never upscaling).
///
/// For grids (iPhone 12 MP / 48 MP, Galaxy 200 MP, etc.), tiles are decoded into the preview
/// accumulator directly — skipping out-of-crop tiles and never allocating the full-resolution
/// canvas — and so are those of an alpha plane of the same size. So is a single HEVC picture
/// without an alpha plane. Other images are decoded under `options.decode` and downscaled.
pub fn decode_preview_rgba8(bytes: &[u8], options: &PreviewOptions) -> Result<Image<u8>, Error> {
    decode_preview(bytes, options, None)
}

/// Like [`decode_preview_rgba8`], with a [`DecodeControl`] for cancellation and progress.
pub fn decode_preview_rgba8_with_control(
    bytes: &[u8],
    options: &PreviewOptions,
    control: &DecodeControl,
) -> Result<Image<u8>, Error> {
    decode_preview(bytes, options, Some(control))
}

fn decode_preview(
    bytes: &[u8],
    options: &PreviewOptions,
    control: Option<&DecodeControl>,
) -> Result<Image<u8>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    #[cfg(feature = "webp")]
    if format::is_webp(bytes) {
        return crate::webp::decode_preview(bytes, options);
    }
    #[cfg(feature = "tiff")]
    if format::is_tiff(bytes) {
        return crate::tiff::decode_preview(bytes, options);
    }
    #[cfg(feature = "png")]
    if format::is_png(bytes) {
        return crate::png::decode_preview(bytes, options);
    }
    let file = format::heif(bytes)?;
    decode_preview_from_file_controlled(&file, file.primary_id, options, control)
}

pub(crate) fn decode_preview_from_file_controlled(
    file: &HeifFile<'_>,
    id: ItemId,
    options: &PreviewOptions,
    control: Option<&DecodeControl>,
) -> Result<Image<u8>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    let info = item_info_controlled(file, id, control)?;
    let (dst_w, dst_h) = fit_dimensions(
        info.width,
        info.height,
        options.max_width,
        options.max_height,
    );
    check_size(dst_w, dst_h, options.decode.max_pixels_for::<u8>())?;

    if let Some(preview) =
        decode_grid_preview(file, id, 0, (dst_w, dst_h), options, control, false)?
    {
        return finish_preview(file, id, preview, options, control);
    }

    if (dst_w, dst_h) != (info.width, info.height)
        && let Some(preview) =
            decode_single_preview(file, id, (dst_w, dst_h), &options.decode, control)?
    {
        return finish_preview(file, id, preview, options, control);
    }

    let decoded: Image<u8> = decode_item_controlled(file, id, 0, &options.decode, control)?;
    let shrunk = shrink_controlled(decoded, options, control)?;
    finish_preview(file, id, shrunk, options, control)
}

/// Downscales an image to the size that `options` ask for.
#[cfg(any(feature = "webp", feature = "tiff", feature = "png"))]
pub(crate) fn shrink(image: Image<u8>, options: &PreviewOptions) -> Image<u8> {
    shrink_controlled(image, options, None).expect("no control cannot cancel")
}

fn shrink_controlled(
    image: Image<u8>,
    options: &PreviewOptions,
    control: Option<&DecodeControl>,
) -> Result<Image<u8>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    let (width, height) = fit_dimensions(
        image.width,
        image.height,
        options.max_width,
        options.max_height,
    );
    if (width, height) == (image.width, image.height) {
        Ok(image)
    } else {
        downscale(&image, (width, height), options.decode.threads(), control)
    }
}

fn finish_preview(
    file: &HeifFile<'_>,
    id: ItemId,
    preview: Image<u8>,
    options: &PreviewOptions,
    control: Option<&DecodeControl>,
) -> Result<Image<u8>, Error> {
    if options.to_srgb {
        to_srgb_with_options_controlled(file, id, preview, &options.decode, control)
    } else {
        Ok(preview)
    }
}

/// Computes target `(width, height)` fitting within `max_w × max_h` while preserving aspect
/// ratio and never upscaling. A bound of `0` leaves that axis unconstrained.
pub(crate) fn fit_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (src_w, src_h);
    }
    let lim_w = if max_w == 0 { src_w } else { max_w.min(src_w) };
    let lim_h = if max_h == 0 { src_h } else { max_h.min(src_h) };
    if lim_w == src_w && lim_h == src_h {
        return (src_w, src_h);
    }
    // Compare lim_w / src_w against lim_h / src_h without floating-point rounding drift.
    let by_width = u64::from(lim_w) * u64::from(src_h) <= u64::from(lim_h) * u64::from(src_w);
    if by_width {
        let h = ((u64::from(src_h) * u64::from(lim_w) + u64::from(src_w) / 2) / u64::from(src_w))
            .clamp(1, u64::from(lim_h)) as u32;
        (lim_w.max(1), h)
    } else {
        let w = ((u64::from(src_w) * u64::from(lim_h) + u64::from(src_h) / 2) / u64::from(src_h))
            .clamp(1, u64::from(lim_w)) as u32;
        (w, lim_h.max(1))
    }
}

/// The preview of a single HEVC picture, drawn from its rows as they come; `None` for another image
/// or one with an alpha plane. Smaller than the image.
fn decode_single_preview(
    file: &HeifFile<'_>,
    id: ItemId,
    size: (u32, u32),
    options: &Options,
    control: Option<&DecodeControl>,
) -> Result<Option<Image<u8>>, Error> {
    let cache = HevcConfigCache::new(file);
    if file.item(id)?.item_type != FourCC(*b"hvc1")
        || alpha_item_cached(file, id, Some(&cache))?.is_some()
    {
        return Ok(None);
    }
    let max_pixels = options.max_canvas_for::<u8>();
    let held = options.max_held::<u8>();
    check_derived_graph(file, id, max_pixels, held, control, Some(&cache))?;
    let (width, height, ..) = hvc1_info_cached(file, id, Some(&cache))?;
    let (crop, xform) = fold_transforms((width, height), transforms(file, id)?)?;
    let (x, y, crop_w, crop_h) = crop.unwrap_or((0, 0, width, height));
    let within = InGrid {
        alpha: crate::is_alpha_item(file, id)?,
        hevc_cache: Some(&cache),
        ..InGrid::default()
    };
    let never = DecodeControl::new();
    let draw_control = control.unwrap_or(&never);
    let ((canvas, _), _) = decode_hvc1_rows(
        file,
        id,
        options,
        max_pixels,
        &mut DecodeWorkspace::default(),
        control,
        within,
        |end, _| {
            let canvas = Canvas::turned((x, y), (crop_w, crop_h), size, xform);
            Ok((canvas, end))
        },
        |(canvas, end), part| {
            let rows = part.rows.start..part.rows.end.min(end.1 as usize);
            each(rows.len().div_ceil(TILE_ROWS), options.threads(), |band| {
                let start = rows.start + band * TILE_ROWS;
                let rows = start..rows.end.min(start + TILE_ROWS);
                let (color, rgba) = (&mut ColorScratch::default(), &mut Vec::new());
                draw_rows(
                    canvas,
                    part,
                    rows,
                    (0, 0),
                    *end,
                    color,
                    rgba,
                    within.alpha,
                    draw_control,
                );
            });
        },
    )?;
    draw_control.check()?;
    Ok(Some(canvas.finish(false)))
}

/// Draws some rows of a tile that is `at` this place of its image and shows up to `size`.
#[allow(clippy::too_many_arguments)] // The tile, where it goes, and buffers to use again.
fn draw_rows(
    canvas: &Canvas,
    part: &TileRows<'_, '_>,
    rows: Range<usize>,
    at: (u32, u32),
    size: (u32, u32),
    color: &mut ColorScratch,
    rgba: &mut Vec<u8>,
    is_alpha: bool,
    control: &DecodeControl,
) {
    let stride = size.0 as usize * 4;
    let mut data = std::mem::take(rgba);
    data.resize(stride * rows.len(), 0);
    let out = data.chunks_exact_mut(stride);
    let shown = (size.0 as usize, size.1 as usize);
    part.convert(out, rows.start, shown, color, is_alpha);
    let image = Image::new(size.0, rows.len() as u32, 8, false, data);
    canvas.draw(&[(&image, (at.0, at.1 + rows.start as u32))], 1, control);
    *rgba = image.data;
}

/// `None` for an image that is not a grid, or one to decode whole.
fn decode_grid_preview(
    file: &HeifFile<'_>,
    id: ItemId,
    depth: u32,
    (dst_w, dst_h): (u32, u32),
    options: &PreviewOptions,
    control: Option<&DecodeControl>,
    is_alpha: bool,
) -> Result<Option<Image<u8>>, Error> {
    if depth > MAX_DEPTH {
        return Err(Error::Invalid("derived images nested too deeply"));
    }
    if file.item(id)?.item_type != FourCC(*b"grid") {
        return Ok(None);
    }
    let cache = HevcConfigCache::new(file);
    let is_alpha = is_alpha || crate::is_alpha_item(file, id)?;
    let alpha = alpha_item_cached(file, id, Some(&cache))?;
    if let Some(alpha) = alpha
        && !alpha_is_aligned_cached(file, id, alpha, control, Some(&cache))?
    {
        return Ok(None);
    }
    // An aperture after a turn: averaging the whole image gives slightly other pixels, kept as is.
    let aperture = |p: &&Property| matches!(p, Property::CleanAperture { .. });
    if transforms(file, id)?
        .skip_while(aperture)
        .any(|p| aperture(&p))
    {
        return Ok(None);
    }
    let (crop, xform) = grid_transforms(file, id)?;
    let grid = grid_tiles_cached(file, id, depth, control, Some(&cache))?;
    let (tw, th) = grid.tile;
    let (grid_w, grid_h) = grid.output;
    check_size(grid_w, grid_h, options.max_canvas_pixels())?;
    let max_pixels = options.decode.max_canvas_for::<u8>();
    check_size(tw, th, max_pixels)?;
    if !grid.cover {
        return Ok(None);
    }

    let (crop_x, crop_y, crop_w, crop_h) = crop.unwrap_or((0, 0, grid_w, grid_h));
    let (out_w, out_h) = xform.output_size(crop_w, crop_h);
    if out_w == 0 || out_h == 0 {
        return Err(Error::Invalid("image size is zero"));
    }
    let (dst_w, dst_h) = fit_dimensions(out_w, out_h, dst_w, dst_h);

    let bit_depth = u8::depth(grid.bit_depth);
    let hevc_options = DecodeOptions::new().with_max_pixels(max_pixels);
    let colour = colour_for_inputs(file, id, None)?;

    struct TileWork {
        tile_id: ItemId,
        at: (u32, u32),
        /// Up to where it shows.
        size: (u32, u32),
    }
    let mut visible = Vec::new();
    for (index, &tile_id) in grid.items.iter().enumerate() {
        let col = index as u32 % grid.columns;
        let row = index as u32 / grid.columns;
        let gx0 = col.saturating_mul(tw);
        let gy0 = row.saturating_mul(th);
        let gx1 = gx0.saturating_add(tw).min(grid_w);
        let gy1 = gy0.saturating_add(th).min(grid_h);
        let ix0 = gx0.max(crop_x);
        let iy0 = gy0.max(crop_y);
        let ix1 = gx1.min(crop_x + crop_w);
        let iy1 = gy1.min(crop_y + crop_h);
        if ix0 < ix1 && iy0 < iy1 {
            visible.push(TileWork {
                tile_id,
                at: (gx0, gy0),
                size: (ix1 - gx0, iy1 - gy0),
            });
        }
    }

    check_tiles(
        file,
        visible.iter().map(|work| work.tile_id),
        depth,
        options.decode.max_canvas_for::<u8>(),
        control,
        Some(&cache),
    )?;

    let threads = options.decode.threads();
    let total = visible.len();
    let tile_options = if threads > 1 && total > 1 {
        options.decode.with_max_threads(1)
    } else {
        options.decode
    };

    let canvas = Canvas::turned((crop_x, crop_y), (crop_w, crop_h), (dst_w, dst_h), xform);
    let never = DecodeControl::new();
    let draw_control = control.unwrap_or(&never);
    let has_alpha = AtomicBool::new(false);
    let draw_whole = |image: &Image<u8>, work: &TileWork| {
        canvas.draw(&[(image, work.at)], tile_options.threads(), draw_control);
    };
    let draw_tile = |work: &TileWork, ws: &mut GridWorkspace<u8>| -> Result<(), Error> {
        let (src_w, src_h) = work.size;
        if !grid.plain {
            let within = InGrid {
                visible: Some((src_w, src_h)),
                colour,
                alpha: is_alpha,
                hevc_cache: Some(&cache),
            };
            let tile: Image<u8> = decode_item_in(
                file,
                work.tile_id,
                depth + 1,
                &tile_options,
                control,
                within,
            )?;
            let size = (tile.width, tile.height);
            if size != (tw, th) && size != (src_w, src_h) {
                return Err(Error::Invalid(
                    "grid tiles have different sizes or bit depths",
                ));
            }
            if tile.has_alpha {
                has_alpha.store(true, Ordering::Relaxed);
            }
            draw_whole(&tile, work);
            return Ok(());
        }
        // Pixels are not taken out of the sums once a tile turns out to be damaged.
        let whole = control.is_some_and(DecodeControl::accepts_damaged_tiles);
        let (color, tile_rgba) = (&mut ws.color, &mut ws.tile_rgba);
        decode_plain_tile(
            file,
            work.tile_id,
            tw,
            th,
            bit_depth,
            u8::depth,
            colour,
            hevc_options,
            &mut ws.decode,
            &cache,
            control,
            whole,
            &mut |part| {
                // A few rows at a time: a tile would take more memory than the sums it is part of.
                let end = part.rows.end.min(src_h as usize);
                for first in (part.rows.start..end).step_by(TILE_ROWS) {
                    let rows = first..end.min(first + TILE_ROWS);
                    draw_rows(
                        &canvas,
                        part,
                        rows,
                        work.at,
                        work.size,
                        color,
                        tile_rgba,
                        is_alpha,
                        draw_control,
                    );
                }
            },
        )
    };
    let damage = Damage::new(control);
    // Nothing of a damaged tile is drawn yet.
    let draw_tile = |work: &TileWork, ws: &mut GridWorkspace<u8>| {
        draw_tile(work, ws).or_else(|e| {
            damage.accept(e)?;
            let (width, height) = work.size;
            let pixel = damaged_pixel::<u8>(file, id, bit_depth)?;
            let data = pixel.repeat(width as usize * height as usize);
            draw_whole(&Image::new(width, height, 8, false, data), work);
            Ok(())
        })
    };

    if threads <= 1 || total <= 1 {
        let mut ws = GridWorkspace::<u8>::default();
        if let Some(c) = control {
            ws.decode.hevc.set_cancel(c.cancel_flag());
        }
        for (done, work) in visible.iter().enumerate() {
            if let Some(c) = control {
                c.check()?;
            }
            draw_tile(work, &mut ws)?;
            if let Some(c) = control {
                c.report(done + 1, total);
            }
        }
    } else {
        let worker_count = threads.min(total);
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let (tx, rx) = mpsc::sync_channel::<Result<(), Error>>(worker_count);
        let visible_ref = &visible;
        let next_ref = &next;
        let failed_ref = &failed;
        let draw_tile = &draw_tile;

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                let tx = tx.clone();
                scope.spawn(move || {
                    let mut ws = GridWorkspace::<u8>::default();
                    if let Some(c) = control {
                        ws.decode.hevc.set_cancel(c.cancel_flag());
                    }
                    loop {
                        if let Some(c) = control
                            && c.is_cancelled()
                        {
                            failed_ref.store(true, Ordering::Relaxed);
                            let _ = tx.send(Err(Error::Cancelled));
                            break;
                        }
                        if failed_ref.load(Ordering::Relaxed) {
                            break;
                        }
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        let Some(work) = visible_ref.get(idx) else {
                            break;
                        };
                        let res = draw_tile(work, &mut ws);
                        let is_err = res.is_err();
                        if is_err {
                            failed_ref.store(true, Ordering::Relaxed);
                        }
                        if tx.send(res).is_err() || is_err {
                            break;
                        }
                    }
                });
            }
            drop(tx);

            let mut first_err = None;
            let mut completed = 0usize;
            for msg in rx {
                match msg {
                    Ok(()) => {
                        completed += 1;
                        if first_err.is_none()
                            && let Some(c) = control
                        {
                            c.report(completed, total);
                        }
                    }
                    Err(e) => {
                        failed_ref.store(true, Ordering::Relaxed);
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            if let Some(e) = first_err {
                return Err(e);
            }
            Ok(())
        })?;
    }

    // Tiles are not drawn once cancelled.
    draw_control.check()?;
    damage.report(total)?;
    let mut grid_alpha = has_alpha.into_inner();
    if !grid_alpha && !grid.plain {
        let mut seen = std::collections::HashSet::new();
        grid_alpha = grid.items.iter().any(|&t| {
            seen.insert(t)
                && item_has_alpha_inner(file, t, depth + 1, control, Some(&cache)).unwrap_or(false)
        });
    }
    let mut preview = canvas.finish(grid_alpha);
    if let Some(alpha) = alpha {
        let size = (dst_w, dst_h);
        let plane = decode_grid_preview(file, alpha, depth + 1, size, options, control, true);
        let plane = plane.and_then(|plane| match plane {
            Some(plane) => Ok(plane),
            None => {
                let options = &options.decode;
                // The check of the tiles of the image did not count it.
                let (max_pixels, held) = (options.max_canvas_for::<u8>(), options.max_held::<u8>());
                check_derived_graph(file, alpha, max_pixels, held, control, Some(&cache))?;
                let plane =
                    decode_item_in(file, alpha, depth + 1, options, control, InGrid::alpha())?;
                downscale(&plane, size, options.threads(), control)
            }
        });
        if let Some(plane) = Damage::alpha(control, plane)? {
            attach_alpha_image(&mut preview, &plane, size)?;
        }
    }
    if preview.has_alpha && !file.referenced_items(id, b"prem").is_empty() {
        unpremultiply(&mut preview);
    }
    Ok(Some(preview))
}

/// Area-averaging downscale to `size`, which the image exceeds.
fn downscale(
    image: &Image<u8>,
    size: (u32, u32),
    threads: usize,
    control: Option<&DecodeControl>,
) -> Result<Image<u8>, Error> {
    let never = DecodeControl::new();
    let control = control.unwrap_or(&never);
    let canvas = Canvas::new((0, 0), (image.width, image.height), size);
    canvas.draw(&[(image, (0, 0))], threads, control);
    control.check()?;
    Ok(canvas.finish(image.has_alpha))
}
