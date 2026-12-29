//! Bounded-memory preview decoding for large HEIC/HEIF photos.
//!
//! A 200 MP photo encoded as a grid of 512×512 tiles takes ~800 MB as a full RGBA8 canvas.
//! [`decode_preview_rgba8`] and [`decode_reader_preview_rgba8`](crate::decode_reader_preview_rgba8)
//! decode grid tiles straight into the downscaled preview buffer (applying `clap`, `irot` and
//! `imir` on the fly and skipping out-of-crop tiles), keeping memory bounded by the tile size
//! plus the preview rather than the full canvas — ideal for WebAssembly, photo
//! galleries, and upload servers.

use crate::control::ControlExt as _;
use std::ops::AddAssign;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;

use crate::hevc::DecodeOptions;
use heifer_isobmff::boxes::Property;
use heifer_isobmff::{FourCC, HeifFile, ItemId};

use crate::color::frame_view_to_rgba_strided_with_scratch;
use crate::{
    Damage, DecodeControl, Error, GridTransform, GridWorkspace, HevcConfigCache, Image, InGrid,
    MAX_DEPTH, MAX_PIXELS, Options, Sample, alpha_is_aligned_cached, alpha_item_cached,
    attach_alpha_image, check_size, check_tiles, colour_for_inputs, damaged_pixel,
    decode_item_controlled, decode_item_in, decode_plain_tile, format, grid_tiles_cached,
    grid_transforms, item_has_alpha_inner, item_info_controlled, to_srgb_with_options_controlled,
    transforms, unpremultiply,
};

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
/// canvas — and so are those of an alpha plane of the same size. Single images, overlays and
/// uncompressed items are decoded under `options.decode` and downscaled.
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
        downscale_rgba8_controlled(&image, width, height, control)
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

/// Integer type of the channel sums in [`Accum`]: `u32` when it cannot overflow, `u64` otherwise.
trait AccumSum: Copy + Default + From<u8> + AddAssign + Into<u64> {}
impl AccumSum for u32 {}
impl AccumSum for u64 {}

#[derive(Clone, Copy, Default)]
struct Accum<S> {
    r: S,
    g: S,
    b: S,
    a: S,
    count: S,
}

impl<S: AccumSum> Accum<S> {
    #[inline]
    fn add(&mut self, px: &[u8]) {
        self.r += S::from(px[0]);
        self.g += S::from(px[1]);
        self.b += S::from(px[2]);
        self.a += S::from(px[3]);
        self.count += S::from(1);
    }

    #[inline]
    fn finish(self) -> [u8; 4] {
        let count: u64 = self.count.into();
        if count == 0 {
            return [0, 0, 0, 255];
        }
        let half = count / 2;
        [
            ((self.r.into() + half) / count) as u8,
            ((self.g.into() + half) / count) as u8,
            ((self.b.into() + half) / count) as u8,
            ((self.a.into() + half) / count) as u8,
        ]
    }
}

/// Most 8-bit samples a `u32` sum can hold: 16,843,009.
const MAX_U32_SAMPLES: u64 = (u32::MAX / 255) as u64;

/// The preview accumulator, with `u32` sums (20 B per output pixel) unless one output pixel may
/// average more than [`MAX_U32_SAMPLES`] source pixels, which only happens for tiny previews of
/// huge canvases.
enum Accums {
    U32(Vec<Accum<u32>>),
    U64(Vec<Accum<u64>>),
}

impl Accums {
    /// Accumulator for averaging `src_w × src_h` pixels into `dst_w × dst_h`, with source
    /// column `x` going to `x * dst_w / src_w` (and rows alike). An output column then gets at
    /// most `ceil(src_w / dst_w)` source columns, so an output pixel at most
    /// `ceil(src_w / dst_w) * ceil(src_h / dst_h)` source pixels.
    fn new(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Self {
        let len = dst_w as usize * dst_h as usize;
        let per_pixel =
            u64::from(src_w.div_ceil(dst_w.max(1))) * u64::from(src_h.div_ceil(dst_h.max(1)));
        if per_pixel <= MAX_U32_SAMPLES {
            Self::U32(vec![Accum::default(); len])
        } else {
            Self::U64(vec![Accum::default(); len])
        }
    }
}

/// Runs `$body` with `$a` bound to the accumulator vector of either width, monomorphizing the
/// body once per sum type so that the per-pixel loops never branch on it.
macro_rules! with_accums {
    ($accums:expr, $a:ident => $body:expr) => {
        match $accums {
            Accums::U32($a) => $body,
            Accums::U64($a) => $body,
        }
    };
}

fn accum_to_rgba8<S: AccumSum>(accum: Vec<Accum<S>>) -> Vec<u8> {
    let mut data = Vec::with_capacity(accum.len() * 4);
    for a in accum {
        data.extend_from_slice(&a.finish());
    }
    data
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
        tx0: u32,
        ty0: u32,
        w: u32,
        h: u32,
        cx0: u32,
        cy0: u32,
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
                tx0: ix0 - gx0,
                ty0: iy0 - gy0,
                w: ix1 - ix0,
                h: iy1 - iy0,
                cx0: ix0 - crop_x,
                cy0: iy0 - crop_y,
            });
        }
    }

    check_tiles(
        file,
        visible.iter().map(|work| work.tile_id),
        depth,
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

    let has_alpha = AtomicBool::new(false);
    // Leaves the pixels of a tile in the workspace, and returns their width.
    let decode_tile = |work: &TileWork, ws: &mut GridWorkspace<u8>| -> Result<u32, Error> {
        let (src_w, src_h) = (work.tx0 + work.w, work.ty0 + work.h);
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
            ws.tile_rgba = tile.data;
            return Ok(tile.width);
        }
        let (view, params, transfer) = decode_plain_tile(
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
        )?;
        let (width, height) = (src_w as usize, src_h as usize);
        ws.tile_rgba.resize(width * 4 * height, 0);
        frame_view_to_rgba_strided_with_scratch(
            &view,
            params,
            transfer,
            &mut ws.tile_rgba,
            width * 4,
            0,
            0,
            width,
            height,
            &mut ws.color,
            is_alpha,
        );
        Ok(src_w)
    };
    let damage = Damage::new(control);
    let decode_tile = |work: &TileWork, ws: &mut GridWorkspace<u8>| {
        decode_tile(work, ws).or_else(|e| {
            damage.accept(e)?;
            let damaged_pixel = damaged_pixel::<u8>(file, id, bit_depth)?;
            let (src_w, src_h) = (work.tx0 + work.w, work.ty0 + work.h);
            ws.tile_rgba = damaged_pixel.repeat(src_w as usize * src_h as usize);
            Ok(src_w)
        })
    };

    let mut accum = Accums::new(out_w, out_h, dst_w, dst_h);

    if threads <= 1 || total <= 1 {
        let mut ws = GridWorkspace::<u8>::default();
        if let Some(c) = control {
            ws.decode.hevc.set_cancel(c.cancel_flag());
        }
        for (done, work) in visible.iter().enumerate() {
            if let Some(c) = control {
                c.check()?;
            }
            let src_w = decode_tile(work, &mut ws)?;
            with_accums!(&mut accum, a => accumulate_tile(
                &ws.tile_rgba,
                src_w,
                work.tx0,
                work.ty0,
                work.w,
                work.h,
                work.cx0,
                work.cy0,
                crop_w,
                crop_h,
                out_w,
                out_h,
                dst_w,
                dst_h,
                xform,
                a,
            ));
            if let Some(c) = control {
                c.report(done + 1, total);
            }
        }
    } else {
        let worker_count = threads.min(total);
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let (tx, rx) = mpsc::sync_channel::<Result<(usize, u32, Vec<u8>), Error>>(worker_count);
        let visible_ref = &visible;
        let next_ref = &next;
        let failed_ref = &failed;
        let decode_tile = &decode_tile;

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
                        let res = decode_tile(work, &mut ws)
                            .map(|src_w| (idx, src_w, std::mem::take(&mut ws.tile_rgba)));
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
                    Ok((idx, src_w, tile_rgba)) => {
                        if first_err.is_none() {
                            let work = &visible_ref[idx];
                            with_accums!(&mut accum, a => accumulate_tile(
                                &tile_rgba,
                                src_w,
                                work.tx0,
                                work.ty0,
                                work.w,
                                work.h,
                                work.cx0,
                                work.cy0,
                                crop_w,
                                crop_h,
                                out_w,
                                out_h,
                                dst_w,
                                dst_h,
                                xform,
                                a,
                            ));
                            completed += 1;
                            if let Some(c) = control {
                                c.report(completed, total);
                            }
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

    damage.report(total)?;
    let data = with_accums!(accum, a => accum_to_rgba8(a));
    let mut grid_alpha = has_alpha.into_inner();
    if !grid_alpha && !grid.plain {
        let mut seen = std::collections::HashSet::new();
        grid_alpha = grid.items.iter().any(|&t| {
            seen.insert(t)
                && item_has_alpha_inner(file, t, depth + 1, control, Some(&cache)).unwrap_or(false)
        });
    }
    let mut preview = Image::new(dst_w, dst_h, 8, grid_alpha, data);
    if let Some(alpha) = alpha {
        let size = (dst_w, dst_h);
        let plane = decode_grid_preview(file, alpha, depth + 1, size, options, control, true);
        let plane = plane.and_then(|plane| match plane {
            Some(plane) => Ok(plane),
            None => {
                let options = &options.decode;
                let plane =
                    decode_item_in(file, alpha, depth + 1, options, control, InGrid::alpha())?;
                downscale_rgba8_controlled(&plane, dst_w, dst_h, control)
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

#[allow(clippy::too_many_arguments)]
fn accumulate_tile<S: AccumSum>(
    tile_rgba: &[u8],
    tw: u32,
    tx0: u32,
    ty0: u32,
    w: u32,
    h: u32,
    cx0: u32,
    cy0: u32,
    crop_w: u32,
    crop_h: u32,
    out_w: u32,
    out_h: u32,
    dst_w: u32,
    dst_h: u32,
    xform: GridTransform,
    accum: &mut [Accum<S>],
) {
    // `map_point` sends a source column to one output axis and a source row to the other, so
    // an output index is the sum of one part that the column decides and one the row does.
    let index = |x: u32, y: u32| {
        let (dx, dy) = xform.map_point(x, y, crop_w, crop_h);
        let ox = (u64::from(dx) * u64::from(dst_w) / u64::from(out_w)) as usize;
        let oy = (u64::from(dy) * u64::from(dst_h) / u64::from(out_h)) as usize;
        (ox, oy * dst_w as usize)
    };
    let columns: Vec<usize> = (0..w)
        .map(|lx| {
            let (ox, oy) = index(cx0 + lx, cy0);
            if xform.swap_xy { oy } else { ox }
        })
        .collect();
    for ly in 0..h {
        let (ox, oy) = index(cx0, cy0 + ly);
        let row = if xform.swap_xy { ox } else { oy };
        let start = ((ty0 + ly) as usize * tw as usize + tx0 as usize) * 4;
        let pixels = &tile_rgba[start..start + 4 * w as usize];
        for (px, column) in pixels.chunks_exact(4).zip(&columns) {
            accum[row + column].add(px);
        }
    }
}

/// Area-averaging downscale of an 8-bit RGBA image to `dst_w × dst_h` (`dst_w <= src.width`,
/// `dst_h <= src.height`).
#[cfg(test)]
pub(crate) fn downscale_rgba8(src: &Image<u8>, dst_w: u32, dst_h: u32) -> Image<u8> {
    downscale_rgba8_controlled(src, dst_w, dst_h, None).expect("no control cannot cancel")
}

fn downscale_rgba8_controlled(
    src: &Image<u8>,
    dst_w: u32,
    dst_h: u32,
    control: Option<&DecodeControl>,
) -> Result<Image<u8>, Error> {
    if let Some(c) = control {
        c.check()?;
    }
    let mut accum = Accums::new(src.width, src.height, dst_w, dst_h);
    with_accums!(&mut accum, a => downscale_into(src, dst_w, dst_h, a, control)?);
    Ok(Image::new(
        dst_w,
        dst_h,
        8,
        src.has_alpha,
        with_accums!(accum, a => accum_to_rgba8(a)),
    ))
}

fn downscale_into<S: AccumSum>(
    src: &Image<u8>,
    dst_w: u32,
    dst_h: u32,
    accum: &mut [Accum<S>],
    control: Option<&DecodeControl>,
) -> Result<(), Error> {
    let src_w = src.width as usize;
    let dst_w_usize = dst_w as usize;
    let (sw64, sh64) = (u64::from(src.width), u64::from(src.height));
    let (dw64, dh64) = (u64::from(dst_w), u64::from(dst_h));

    for y in 0..src.height {
        if y & 15 == 0
            && let Some(c) = control
        {
            c.check()?;
        }
        let oy = (u64::from(y) * dh64 / sh64) as usize;
        let src_row = y as usize * src_w;
        let dst_row = oy * dst_w_usize;
        for x in 0..src.width {
            let ox = (u64::from(x) * dw64 / sw64) as usize;
            let s = (src_row + x as usize) * 4;
            accum[dst_row + ox].add(&src.data[s..s + 4]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The accumulation before `Accum` was generic: `u64` sums for every output pixel.
    fn downscale_u64_reference(src: &Image<u8>, dst_w: u32, dst_h: u32) -> Vec<u8> {
        let mut accum = vec![Accum::<u64>::default(); dst_w as usize * dst_h as usize];
        downscale_into(src, dst_w, dst_h, &mut accum, None).unwrap();
        accum_to_rgba8(accum)
    }

    fn pattern(width: u32, height: u32) -> Image<u8> {
        let mut state = 0x9e37_79b9_u32;
        let data = (0..width as usize * height as usize * 4)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state >> 24) as u8
            })
            .collect();
        Image::new(width, height, 8, true, data)
    }

    #[test]
    fn accums_use_u32_sums_while_they_cannot_overflow() {
        let narrow = |w, h, dw, dh| matches!(Accums::new(w, h, dw, dh), Accums::U32(_));
        assert_eq!(MAX_U32_SAMPLES * 255, u64::from(u32::MAX));
        assert!(narrow(16_843_009, 1, 1, 1));
        assert!(!narrow(16_843_010, 1, 1, 1));
        assert!(narrow(4104, 4104, 1, 1));
        assert!(!narrow(4105, 4104, 1, 1));
        // ceil(8209 / 2) = 4105 source columns can reach one output column.
        assert!(narrow(8207, 4104, 2, 1));
        assert!(!narrow(8209, 4104, 2, 1));
        // A 12 MP photo fitted to 2880×2160, and the default 2^28 canvas fitted to 16×16.
        assert!(narrow(4032, 3024, 2880, 2160));
        assert!(narrow(1 << 14, 1 << 14, 16, 16));
        assert!(!narrow(1 << 14, 1 << 14, 3, 3));
    }

    #[test]
    fn accumulate_tile_maps_every_pixel_like_map_point() {
        // A 90x70 crop in tiles of 40x30, the first column and row of which lie 3 and 5
        // pixels outside the crop.
        let (crop_w, crop_h, tw, th) = (90, 70, 40, 30);
        let tile = pattern(tw, th);
        for (swap_xy, flip_x, flip_y) in [
            (false, false, false),
            (false, true, false),
            (false, false, true),
            (false, true, true),
            (true, false, false),
            (true, true, false),
            (true, false, true),
            (true, true, true),
        ] {
            let xform = GridTransform {
                swap_xy,
                flip_x,
                flip_y,
            };
            let (out_w, out_h) = xform.output_size(crop_w, crop_h);
            let (dst_w, dst_h) = fit_dimensions(out_w, out_h, 31, 29);
            let cells = dst_w as usize * dst_h as usize;
            let mut got = vec![Accum::<u32>::default(); cells];
            let mut expected = vec![Accum::<u32>::default(); cells];
            for (tx0, ty0, cx0, cy0) in [(3, 5, 0, 0), (0, 0, 37, 25), (0, 0, 50, 40)] {
                let (w, h) = (tw - tx0, th - ty0);
                accumulate_tile(
                    &tile.data, tw, tx0, ty0, w, h, cx0, cy0, crop_w, crop_h, out_w, out_h, dst_w,
                    dst_h, xform, &mut got,
                );
                for (y, x) in (0..h).flat_map(|y| (0..w).map(move |x| (y, x))) {
                    let (dx, dy) = xform.map_point(cx0 + x, cy0 + y, crop_w, crop_h);
                    let cell = (dy * dst_h / out_h) * dst_w + dx * dst_w / out_w;
                    let from = (((ty0 + y) * tw + tx0 + x) * 4) as usize;
                    expected[cell as usize].add(&tile.data[from..from + 4]);
                }
            }
            assert!(
                accum_to_rgba8(got) == accum_to_rgba8(expected),
                "swap_xy {swap_xy}, flip_x {flip_x}, flip_y {flip_y}"
            );
        }
    }

    #[test]
    fn u32_downscale_is_byte_identical_to_u64() {
        let src = pattern(257, 131);
        for (dst_w, dst_h) in [
            (1, 1),
            (2, 1),
            (7, 3),
            (64, 33),
            (100, 51),
            (256, 130),
            (257, 131),
        ] {
            assert!(matches!(
                Accums::new(src.width, src.height, dst_w, dst_h),
                Accums::U32(_)
            ));
            let mut narrow = vec![Accum::<u32>::default(); dst_w as usize * dst_h as usize];
            downscale_into(&src, dst_w, dst_h, &mut narrow, None).unwrap();
            let expected = downscale_u64_reference(&src, dst_w, dst_h);
            assert!(accum_to_rgba8(narrow) == expected, "{dst_w}x{dst_h}");
            let scaled = downscale_rgba8(&src, dst_w, dst_h);
            assert!(scaled.data == expected, "{dst_w}x{dst_h}");
            assert_eq!((scaled.width, scaled.height), (dst_w, dst_h));
            assert!(scaled.has_alpha);
        }
    }

    #[test]
    fn downscale_uses_u64_sums_where_u32_would_overflow() {
        // 4105 × 4104 = 16,846,920 pixels into one: 255 times that exceeds `u32::MAX`.
        let (width, height) = (4105, 4104);
        let src = Image::new(
            width,
            height,
            8,
            true,
            [255, 128, 1, 254].repeat(width as usize * height as usize),
        );
        assert!(matches!(Accums::new(width, height, 1, 1), Accums::U64(_)));
        assert_eq!(downscale_rgba8(&src, 1, 1).data, [255, 128, 1, 254]);
        assert_eq!(
            downscale_rgba8(&src, 2, 1).data,
            [255, 128, 1, 254].repeat(2)
        );
    }
}
