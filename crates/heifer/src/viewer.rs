//! Moving and zooming in a large photo without decoding the same tiles again.

#[cfg(all(feature = "_heif", feature = "color"))]
use std::collections::{BTreeMap, HashMap};
#[cfg(all(feature = "_heif", feature = "color"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(all(feature = "_heif", feature = "color"))]
use std::sync::{Mutex, PoisonError};

#[cfg(all(feature = "_heif", feature = "color"))]
use heifer_isobmff::{HeifFile, ItemId};

#[cfg(all(feature = "_heif", feature = "color"))]
use crate::control::ControlExt as _;
#[cfg(any(not(feature = "_heif"), feature = "color"))]
use crate::format;
#[cfg(all(feature = "_heif", feature = "color"))]
use crate::format::check_size;
#[cfg(all(feature = "_heif", feature = "color"))]
use crate::format::fit_dimensions;
#[cfg(all(feature = "_heif", feature = "color"))]
use crate::heif::canvas::{Canvas, each};
#[cfg(all(feature = "_heif", feature = "color"))]
use crate::heif::{
    Damage, alpha_item, check_tiles, decode_srgb_item_controlled, grid_region_plan,
    grid_tiles_cached, grid_transforms, item_info,
};
use crate::{DecodeControl, Error, Image, ImageInfo, Options, Region, decode_thumbnail_srgb_rgba8};

/// Default budget of the parts kept: 67 megapixels.
#[cfg(all(feature = "_heif", feature = "color"))]
const CACHE_BYTES: usize = 256 << 20;

/// Smallest side of a part, but the last one: smaller tiles are grouped, since each part costs a
/// look at the whole list of tiles.
#[cfg(all(feature = "_heif", feature = "color"))]
const MIN_SIDE: u32 = 512;

/// A HEIF or AVIF photo to look at. It decodes the tiles that each [`view`](Self::view) needs and
/// keeps them for the next ones, so that moving and zooming in a large photo does not start
/// again each time.
///
/// Pixels are 8-bit sRGB, those of [`decode_srgb_rgba8`](crate::decode_srgb_rgba8).
///
/// ```no_run
/// use heifer::{DecodeControl, Region, Viewer};
///
/// let mut viewer = Viewer::open(std::fs::read("photo.heic")?)?;
/// // The small image stored in the file, to show at once.
/// let first = viewer.thumbnail()?;
///
/// // One control per view: another thread calls `control.cancel()` when the user moves on.
/// let control = DecodeControl::new();
/// let (width, height) = (viewer.info().width, viewer.info().height);
/// let whole = viewer.view(Region::new(0, 0, width, height), (1920, 1080), &control)?;
/// let detail = viewer.view(Region::new(4000, 3000, 1920, 1080), (1920, 1080), &control)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Viewer {
    bytes: Vec<u8>,
    options: Options,
    info: ImageInfo,
    /// Where the parts start and the last one ends, in the displayed image. Those of a grid follow
    /// its tiles; other images are a single part.
    #[cfg(all(feature = "_heif", feature = "color"))]
    columns: Vec<u32>,
    #[cfg(all(feature = "_heif", feature = "color"))]
    rows: Vec<u32>,
    #[cfg(all(feature = "_heif", feature = "color"))]
    cache: Cache,
}

impl Viewer {
    /// Opens a HEIF or AVIF file with a still image, without decoding it. The other formats, and
    /// files that only have a sequence, are [`Error::Unsupported`].
    pub fn open(bytes: Vec<u8>) -> Result<Self, Error> {
        Self::open_with_options(bytes, Options::default())
    }

    /// Like [`open`](Self::open), with the options of every view. Their size and memory limits are
    /// for each part decoded, and for the image that a view returns.
    pub fn open_with_options(bytes: Vec<u8>, options: Options) -> Result<Self, Error> {
        #[cfg(not(feature = "_heif"))]
        {
            let _ = options;
            Err(format::no_heif(&bytes))
        }
        #[cfg(all(feature = "_heif", not(feature = "color")))]
        {
            let _ = (bytes, options);
            Err(Error::Unsupported(
                "Viewer requires the `color` feature".into(),
            ))
        }
        #[cfg(all(feature = "_heif", feature = "color"))]
        {
            let file = format::heif(&bytes)?;
            let info = item_info(&file, file.primary_id)?;
            let (columns, rows) = match tile_edges(&file, file.primary_id)? {
                Some((columns, rows)) => (group(&columns), group(&rows)),
                None => (vec![0, info.width], vec![0, info.height]),
            };
            Ok(Self {
                bytes,
                options,
                info,
                columns,
                rows,
                cache: Cache::new(CACHE_BYTES),
            })
        }
    }

    /// Sets how many bytes of decoded pixels are kept between views, 256 MiB by default, at 4 per
    /// pixel: enough for 67 megapixels. Views that show more decode the rest again, so a photo of 200
    /// needs 800 MiB to be kept whole. An image that is not made of tiles is kept whole, or not at
    /// all if it is larger: then each view decodes it again.
    #[must_use]
    pub fn with_cache_bytes(
        #[cfg_attr(not(all(feature = "_heif", feature = "color")), allow(unused_mut))] mut self,
        max_bytes: usize,
    ) -> Self {
        #[cfg(all(feature = "_heif", feature = "color"))]
        {
            self.cache = Cache::new(max_bytes);
        }
        #[cfg(not(all(feature = "_heif", feature = "color")))]
        let _ = max_bytes;
        self
    }

    /// The size of the photo as displayed, and what else its headers tell.
    pub fn info(&self) -> &ImageInfo {
        &self.info
    }

    /// The small image stored in the file, or `None` without one: see
    /// [`decode_thumbnail`](crate::decode_thumbnail).
    pub fn thumbnail(&self) -> Result<Option<Image<u8>>, Error> {
        decode_thumbnail_srgb_rgba8(&self.bytes, &self.options)
    }

    /// The part of the photo in `region`, reduced to fit in `max_size` (width and height, `0` for
    /// no limit) with the mean of the pixels, and never enlarged. At full size, pixels are those of
    /// [`decode_region_srgb_rgba8`](crate::decode_region_srgb_rgba8), and like there a region is
    /// cut at the bounds of the photo.
    ///
    /// Once `control` is cancelled, this returns [`Error::Cancelled`] within the time of a tile or
    /// so, and what was decoded until then is kept for the next view, which needs a new control.
    /// Progress counts the parts that the view shows, those already kept included.
    pub fn view(
        &mut self,
        region: Region,
        max_size: (u32, u32),
        control: &DecodeControl,
    ) -> Result<Image<u8>, Error> {
        #[cfg(not(all(feature = "_heif", feature = "color")))]
        {
            let _ = (region, max_size, control);
            unreachable!("Viewer cannot be constructed without `_heif` and `color`")
        }
        #[cfg(all(feature = "_heif", feature = "color"))]
        {
            control.check()?;
            let (x, y) = (
                region.x.min(self.info.width),
                region.y.min(self.info.height),
            );
            let w = region.width.min(self.info.width - x);
            let h = region.height.min(self.info.height - y);
            let size = fit_dimensions(w, h, max_size.0, max_size.1);
            if w == 0 || h == 0 {
                let mut empty = Image::filled_samples(0, 0, 8, [0; 4]);
                empty.has_alpha = self.info.has_alpha;
                return Ok(empty);
            }
            check_size(size.0, size.1, self.options.max_canvas_for::<u8>())?;

            let across = self.columns.len() - 1;
            let mut kept = Vec::new();
            let mut missing = Vec::new();
            self.cache.start_view();
            for row in shown(&self.rows, y, h) {
                for column in shown(&self.columns, x, w) {
                    let index = row * across + column;
                    let part = Region::new(
                        self.columns[column],
                        self.rows[row],
                        self.columns[column + 1] - self.columns[column],
                        self.rows[row + 1] - self.rows[row],
                    );
                    if self.cache.touch(index) {
                        kept.push((index, part));
                    } else {
                        missing.push((index, part));
                    }
                }
            }
            let total = kept.len() + missing.len();
            let threads = self.options.threads();
            let canvas = Canvas::new((x, y), (w, h), size);
            let whole = across == 1 && self.rows.len() == 2;
            // The headers of an overlay do not tell whether its images hide a transparent background.
            let alpha_of = |image: &Image<u8>| {
                if whole {
                    image.has_alpha
                } else {
                    self.info.has_alpha
                }
            };
            if !kept.is_empty() {
                let place = |(index, part): &(usize, Region)| {
                    let (_, image) = self.cache.parts.get(index)?;
                    Some((image, (part.x, part.y)))
                };
                let kept: Vec<_> = kept.iter().filter_map(place).collect();
                canvas.draw(&kept, threads, control);
                control.check()?;
                control.report(kept.len(), total);
            }
            if missing.is_empty() {
                let part = self.cache.parts.values().next();
                let has_alpha = part.map_or(self.info.has_alpha, |(_, image)| alpha_of(image));
                return Ok(canvas.finish(has_alpha));
            }

            let file = format::heif(&self.bytes)?;
            if !whole {
                // Each part has its own limits, and a file can name one tile for all of them.
                let shown = Region::new(x, y, w, h);
                let alpha = alpha_item(&file, file.primary_id)?;
                for id in std::iter::once(file.primary_id).chain(alpha) {
                    let tiles = grid_region_plan(&file, id, shown)?.map(|plan| plan.tile_ids);
                    let tiles = tiles.unwrap_or_default().into_iter();
                    let max_pixels = self.options.max_canvas_for::<u8>();
                    check_tiles(&file, tiles, 0, max_pixels, Some(control), None)?;
                }
            }
            let workers = threads.min(missing.len());
            let options = self.options.with_max_threads(threads / workers);
            let damage = Damage::new(Some(control));
            let has_alpha = AtomicBool::new(self.info.has_alpha);
            // Decodes and draws a part, and gives it back if it is to be kept.
            let show = |part: Region| -> Result<Option<Image<u8>>, Error> {
                let region = (!whole).then_some(part);
                let own = control.for_part();
                let image = decode_srgb_item_controlled(
                    &file,
                    file.primary_id,
                    region,
                    &options,
                    Some(&own),
                );
                let (image, complete) = match image {
                    Ok(image) => {
                        has_alpha.store(alpha_of(&image), Ordering::Relaxed);
                        (image, own.damaged_tiles() == 0)
                    }
                    Err(error) => {
                        damage.accept(error)?;
                        let black = [0, 0, 0, 255];
                        let black = Image::filled_samples(part.width, part.height, 8, black);
                        (black, false)
                    }
                };
                control.report_damaged_tiles(own.damaged_tiles());
                canvas.draw(&[(&image, (part.x, part.y))], options.threads(), control);
                // Damaged parts are decoded again for each view, which has to tell that they are.
                Ok(complete.then_some(image))
            };
            let progress = Mutex::new((&mut self.cache, total - missing.len(), Ok(())));
            let lock = || progress.lock().unwrap_or_else(PoisonError::into_inner);
            each(missing.len(), workers, |next| {
                if lock().2.is_err() {
                    return;
                }
                let (index, part) = missing[next];
                let image = show(part);
                let (cache, done, result) = &mut *lock();
                match image {
                    Ok(image) => {
                        if let Some(image) = image {
                            cache.keep(index, image);
                        }
                        *done += 1;
                        control.report(*done, total);
                    }
                    Err(error) if result.is_ok() => *result = Err(error),
                    Err(_) => {}
                }
            });
            progress
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .2?;
            control.check()?;
            damage.report(total)?;
            Ok(canvas.finish(has_alpha.into_inner()))
        }
    }
}

impl std::fmt::Debug for Viewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(all(feature = "_heif", feature = "color"))]
        let cached_bytes = self.cache.bytes;
        #[cfg(not(all(feature = "_heif", feature = "color")))]
        let cached_bytes = 0usize;
        f.debug_struct("Viewer")
            .field("info", &self.info)
            .field("options", &self.options)
            .field("cached_bytes", &cached_bytes)
            .finish_non_exhaustive()
    }
}

/// The parts kept, the last used first to stay.
#[cfg(all(feature = "_heif", feature = "color"))]
struct Cache {
    /// Each part with when it was last used.
    parts: HashMap<usize, (u64, Image<u8>)>,
    /// Their indices, by time.
    order: BTreeMap<u64, usize>,
    time: u64,
    /// When the current view started: it does not push out its own parts, or one that is larger
    /// than the cache would leave nothing useful.
    view: u64,
    bytes: usize,
    max_bytes: usize,
}

#[cfg(all(feature = "_heif", feature = "color"))]
impl Cache {
    fn new(max_bytes: usize) -> Self {
        Self {
            parts: HashMap::new(),
            order: BTreeMap::new(),
            time: 0,
            view: 0,
            bytes: 0,
            max_bytes,
        }
    }

    fn start_view(&mut self) {
        self.view = self.time;
    }

    /// Whether the part is there. It is then one of the last to go.
    fn touch(&mut self, index: usize) -> bool {
        let Some((time, _)) = self.parts.get_mut(&index) else {
            return false;
        };
        self.order.remove(time);
        *time = self.time;
        self.order.insert(self.time, index);
        self.time += 1;
        true
    }

    fn keep(&mut self, index: usize, image: Image<u8>) {
        while self.bytes + image.data.len() > self.max_bytes {
            match self.order.first_key_value() {
                Some((&time, &oldest)) if time < self.view => {
                    self.order.remove(&time);
                    if let Some((_, image)) = self.parts.remove(&oldest) {
                        self.bytes -= image.data.len();
                    }
                }
                _ => return,
            }
        }
        self.bytes += image.data.len();
        self.parts.insert(index, (self.time, image));
        self.order.insert(self.time, index);
        self.time += 1;
    }
}

/// The parts between `edges` that show in the `length` pixels from `start`.
#[cfg(all(feature = "_heif", feature = "color"))]
fn shown(edges: &[u32], start: u32, length: u32) -> std::ops::Range<usize> {
    let first = edges.partition_point(|&edge| edge <= start) - 1;
    first..edges.partition_point(|&edge| edge < start + length)
}

/// Leaves out the edges less than [`MIN_SIDE`] after the one before.
#[cfg(all(feature = "_heif", feature = "color"))]
fn group(edges: &[u32]) -> Vec<u32> {
    let mut kept = vec![0];
    let mut last = 0;
    for &edge in &edges[1..edges.len() - 1] {
        if edge - last >= MIN_SIDE {
            kept.push(edge);
            last = edge;
        }
    }
    kept.push(edges[edges.len() - 1]);
    kept
}

/// The columns and rows where the tiles of a photo meet in the displayed image, from 0 to its size.
/// `None` if its regions do not decode on their own, or need parts of several tiles of its alpha
/// plane, which would be decoded several times.
#[cfg(all(feature = "_heif", feature = "color"))]
fn tile_edges(file: &HeifFile<'_>, id: ItemId) -> Result<Option<Edges>, Error> {
    let Some(edges) = grid_edges(file, id)? else {
        return Ok(None);
    };
    let Some(alpha) = alpha_item(file, id)? else {
        return Ok(Some(edges));
    };
    let same =
        alpha_item(file, alpha)?.is_none() && grid_edges(file, alpha)?.as_ref() == Some(&edges);
    Ok(same.then_some(edges))
}

/// Columns, then rows.
#[cfg(all(feature = "_heif", feature = "color"))]
type Edges = (Vec<u32>, Vec<u32>);

#[cfg(all(feature = "_heif", feature = "color"))]
fn grid_edges(file: &HeifFile<'_>, id: ItemId) -> Result<Option<Edges>, Error> {
    if grid_region_plan(file, id, Region::new(0, 0, 1, 1))?.is_none() {
        return Ok(None);
    }
    let grid = grid_tiles_cached(file, id, 0, None, None)?;
    // Tiles made of other images may be overlays, which only tell once decoded if they are opaque.
    for &tile in grid.items {
        if !file.referenced_items(tile, b"dimg").is_empty() {
            return Ok(None);
        }
    }
    let (crop, turn) = grid_transforms(file, id)?;
    let (x, y, w, h) = crop.unwrap_or((0, 0, grid.output.0, grid.output.1));
    let edges = |tile: u32, count: u32, start: u32, length: u32, flip: bool| {
        let inside = (1..count)
            .map(|i| i * tile)
            .filter(|&edge| edge > start && edge < start + length)
            .map(|edge| edge - start);
        let mut edges: Vec<u32> = std::iter::once(0).chain(inside).chain([length]).collect();
        if flip {
            edges = edges.into_iter().rev().map(|edge| length - edge).collect();
        }
        edges
    };
    let columns = edges(grid.tile.0, grid.columns, x, w, turn.flip_x);
    let rows = edges(grid.tile.1, grid.rows, y, h, turn.flip_y);
    Ok(Some(if turn.swap_xy {
        (rows, columns)
    } else {
        (columns, rows)
    }))
}

#[cfg(all(test, feature = "_heif", feature = "color"))]
mod tests {
    use super::*;

    #[test]
    fn small_tiles_are_grouped() {
        assert_eq!(group(&[0, 300]), [0, 300]);
        assert_eq!(group(&[0, 512, 1024, 1100]), [0, 512, 1024, 1100]);
        assert_eq!(group(&[0, 100, 612, 1124]), [0, 612, 1124]);
        assert_eq!(group(&[0, 256, 512, 768, 1024, 1280]), [0, 512, 1024, 1280]);
    }

    #[test]
    fn shown_parts_touch_the_region() {
        let edges = [0, 512, 1024, 1100];
        assert_eq!(shown(&edges, 0, 1100), 0..3);
        assert_eq!(shown(&edges, 511, 1), 0..1);
        assert_eq!(shown(&edges, 511, 2), 0..2);
        assert_eq!(shown(&edges, 512, 512), 1..2);
        assert_eq!(shown(&edges, 1099, 1), 2..3);
    }

    #[test]
    fn the_cache_drops_the_parts_of_older_views_only() {
        let part = || Image::filled_samples(1, 1, 8, [0u8; 4]);
        let mut cache = Cache::new(12);
        for index in 0..5 {
            cache.keep(index, part());
        }
        let kept = |cache: &Cache| {
            let mut kept: Vec<_> = cache.parts.keys().copied().collect();
            kept.sort_unstable();
            assert_eq!(
                (cache.bytes, cache.order.len()),
                (kept.len() * 4, kept.len())
            );
            kept
        };
        // The last two would have pushed out parts of the same view.
        assert_eq!(kept(&cache), [0, 1, 2]);
        cache.start_view();
        assert!(cache.touch(0));
        assert!(!cache.touch(3));
        cache.keep(3, part());
        assert_eq!(kept(&cache), [0, 2, 3]);
        cache.keep(4, part());
        cache.keep(5, part());
        assert_eq!(kept(&cache), [0, 3, 4]);
    }
}
