//! `Viewer`: whatever was looked at before, a view is that part of the whole image.
#![cfg(all(
    feature = "heic",
    feature = "heic-encoder",
    feature = "color",
    feature = "metadata"
))]

use std::sync::{Arc, Mutex};

use heifer::{
    CleanAperture, DecodeControl, EncodeOptions, EncodeSpeed, Error, Image, MetadataPatch, Options,
    Region, TransformAction, Viewer,
};

const WIDTH: u32 = 2600;
const HEIGHT: u32 = 1600;
/// The tiles of our encoder: 3 × 2 of them here.
const TILE: (u32, u32) = (896, 832);
const PARTS: usize = 6;

fn photo(alpha: bool) -> Vec<u8> {
    let pixel = |i: u32| {
        let (x, y) = (i % WIDTH, i / WIDTH);
        let a = if alpha { 60 + y / 8 } else { 255 };
        [30 + x / 10, 30 + y / 7, 100 + (x ^ y) % 64, a].map(|v| v as u8)
    };
    let rgba: Vec<u8> = (0..WIDTH * HEIGHT).flat_map(pixel).collect();
    let options = EncodeOptions::new().with_speed(EncodeSpeed::Fastest);
    heifer::encode_rgba8(WIDTH, HEIGHT, &rgba, &options).unwrap()
}

/// The part of `whole` in `region`, each pixel the mean of those it stands for.
fn expected(whole: &Image<u8>, region: Region, (dst_w, dst_h): (u32, u32)) -> Image<u8> {
    let mut sums = vec![[0u32; 5]; (dst_w * dst_h) as usize];
    for y in 0..region.height {
        for x in 0..region.width {
            let to = y * dst_h / region.height * dst_w + x * dst_w / region.width;
            let from = ((region.y + y) * whole.width + region.x + x) as usize * 4;
            let sum = &mut sums[to as usize];
            for (sum, value) in sum.iter_mut().zip(&whole.data[from..from + 4]) {
                *sum += u32::from(*value);
            }
            sum[4] += 1;
        }
    }
    let data = sums
        .iter()
        .flat_map(|&[r, g, b, a, count]| [r, g, b, a].map(|v| ((v + count / 2) / count) as u8))
        .collect();
    Image::new(dst_w, dst_h, 8, whole.has_alpha, data)
}

fn check(viewer: &mut Viewer, whole: &Image<u8>, region: Region, max: (u32, u32)) {
    let view = viewer.view(region, max, &DecodeControl::new()).unwrap();
    assert!(view.width <= max.0 && view.height <= max.1);
    let expected = expected(whole, region, (view.width, view.height));
    assert!(view == expected, "{region:?} in {max:?}");
}

/// Moves and zooms in `bytes`, keeping no pixel, about a tile, or all of them.
fn look_around(bytes: &[u8], seed: u32) {
    let whole = heifer::decode_srgb_rgba8(bytes, &Options::new()).unwrap();
    let (w, h) = (whole.width, whole.height);
    let mut random = seed;
    let mut below = |limit: u32| {
        random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (random >> 8) % limit
    };
    let budgets = [0, 4_000_000, usize::MAX];
    let mut viewers = budgets.map(|budget| {
        let threads = if budget == 0 { 1 } else { 4 };
        let options = Options::new().with_max_threads(threads);
        let viewer = Viewer::open_with_options(bytes.to_vec(), options).unwrap();
        assert_eq!((viewer.info().width, viewer.info().height), (w, h));
        viewer.with_cache_bytes(budget)
    });
    for _ in 0..2 {
        let (x, y) = (below(w), below(h));
        let region = Region::new(x, y, 1 + below(w - x), 1 + below(h - y));
        let max = (1 + below(900), 1 + below(900));
        for viewer in &mut viewers {
            check(viewer, &whole, region, max);
        }
    }
    for viewer in &mut viewers {
        check(viewer, &whole, Region::new(w - 1, h / 2, 1, 1), (1, 1));
        check(viewer, &whole, Region::new(0, 0, w, h), (w, h));
    }
}

#[test]
fn views_are_parts_of_the_whole_image() {
    look_around(&photo(false), 1);
}

#[test]
fn views_follow_the_transforms_and_the_alpha_plane() {
    let bytes = photo(true);
    let aperture = CleanAperture {
        width: (1501, 1),
        height: (1003, 1),
        horiz_offset: (-101, 2),
        vert_offset: (51, 2),
    };
    let turned = |quarters| MetadataPatch::new().with_rotation(TransformAction::Set(quarters));
    let patches = [
        turned(1),
        turned(2).with_mirror(TransformAction::Set(true)),
        turned(3)
            .with_mirror(TransformAction::Set(false))
            .with_clean_aperture(TransformAction::Set(aperture)),
    ];
    std::thread::scope(|scope| {
        for (seed, patch) in patches.iter().enumerate() {
            let bytes = heifer::remux_metadata(&bytes, patch).unwrap();
            scope.spawn(move || look_around(&bytes, seed as u32));
        }
    });
}

#[test]
fn views_of_real_files_are_parts_of_the_whole_image() {
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures");
    for entry in std::fs::read_dir(fixtures).into_iter().flatten() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "heic") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        // Files that only have a sequence.
        let Ok(mut viewer) = Viewer::open(bytes.clone()) else {
            continue;
        };
        let whole = heifer::decode_srgb_rgba8(&bytes, &Options::new()).unwrap();
        let (w, h) = (whole.width, whole.height);
        check(&mut viewer, &whole, Region::new(0, 0, w, h), (w, h));
        let middle = Region::new(w / 4, h / 4, w / 2, h / 2);
        check(&mut viewer, &whole, middle, (100, 100));
        let thumbnail = heifer::decode_thumbnail_srgb_rgba8(&bytes, &Options::new()).unwrap();
        assert_eq!(viewer.thumbnail().unwrap(), thumbnail);
    }
}

/// Parts done, and all of them.
type Reports = Arc<Mutex<Vec<(usize, usize)>>>;

/// A control that writes down its progress.
fn recorder() -> (DecodeControl, Reports) {
    let reports = Arc::new(Mutex::new(Vec::new()));
    let written = Arc::clone(&reports);
    let control = DecodeControl::new().with_progress(move |progress| {
        written
            .lock()
            .unwrap()
            .push((progress.completed, progress.total))
    });
    (control, reports)
}

#[test]
fn parts_already_seen_are_not_decoded_again() {
    let mut viewer = Viewer::open(photo(false)).unwrap();
    let left = Region::new(0, 0, TILE.0, HEIGHT);
    let whole = Region::new(0, 0, WIDTH, HEIGHT);
    for (region, expected) in [
        (left, vec![(1, 2), (2, 2)]),
        (left, vec![(2, 2)]),
        (whole, (2..=PARTS).map(|done| (done, PARTS)).collect()),
        (whole, vec![(PARTS, PARTS)]),
    ] {
        let (control, reports) = recorder();
        viewer.view(region, (300, 300), &control).unwrap();
        assert_eq!(*reports.lock().unwrap(), expected, "{region:?}");
    }
}

#[test]
fn a_cancelled_view_keeps_what_it_decoded() {
    let bytes = photo(false);
    let whole = heifer::decode_srgb_rgba8(&bytes, &Options::new()).unwrap();
    let region = Region::new(0, 0, WIDTH, HEIGHT);
    for threads in [1, 4] {
        let options = Options::new().with_max_threads(threads);
        let mut viewer = Viewer::open_with_options(bytes.clone(), options).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel::<DecodeControl>();
        let receiver = Mutex::new(receiver);
        // The first part done cancels the rest, as another thread would.
        let control = DecodeControl::new().with_progress(move |_| {
            if let Ok(control) = receiver.lock().unwrap().try_recv() {
                control.cancel();
            }
        });
        sender.send(control.clone()).unwrap();
        let cancelled = viewer.view(region, (500, 500), &control);
        assert!(matches!(cancelled, Err(Error::Cancelled)));
        // The same control stays cancelled, even for a view that needs nothing new.
        let again = viewer.view(Region::new(0, 0, 1, 1), (1, 1), &control);
        assert!(matches!(again, Err(Error::Cancelled)));

        let (control, reports) = recorder();
        let view = viewer.view(region, (500, 500), &control).unwrap();
        assert!(view == expected(&whole, region, (view.width, view.height)));
        let first = reports.lock().unwrap()[0];
        assert!(first.0 >= 1 && first.1 == PARTS, "{first:?}");
        assert!(threads > 1 || first.0 == 1, "{first:?}");
    }
}

/// The file with the data of the tile `item` going past its end, as in `damaged.rs`.
fn lose(bytes: &mut [u8], item: u16) {
    let iloc = bytes.windows(4).position(|w| w == b"iloc").unwrap();
    let entry = iloc + 12 + (usize::from(item) - 1) * 14;
    assert_eq!(bytes[entry..entry + 2], item.to_be_bytes());
    bytes[entry + 10..entry + 14].copy_from_slice(&0x7FFF_FFFF_u32.to_be_bytes());
}

#[test]
fn damaged_parts_are_told_each_time() {
    let mut bytes = photo(false);
    lose(&mut bytes, 2);
    let control = DecodeControl::new().with_damaged_tiles();
    let whole = heifer::decode_srgb_rgba8_with_control(&bytes, &Options::new(), &control).unwrap();
    let mut viewer = Viewer::open(bytes).unwrap();
    let region = Region::new(100, 100, WIDTH - 100, HEIGHT - 100);
    assert!(viewer.view(region, (0, 0), &DecodeControl::new()).is_err());
    for _ in 0..2 {
        let control = DecodeControl::new().with_damaged_tiles();
        let view = viewer.view(region, (0, 0), &control).unwrap();
        assert!(view == whole.crop(region.x, region.y, region.width, region.height));
        assert_eq!(control.damaged_tiles(), 1);
    }
    // Nothing else to show.
    let lost = Region::new(TILE.0, 0, 10, 10);
    let control = DecodeControl::new().with_damaged_tiles();
    assert!(viewer.view(lost, (0, 0), &control).is_err());
}

#[test]
fn regions_are_cut_and_limits_kept() {
    let bytes = photo(false);
    let mut viewer = Viewer::open(bytes.clone()).unwrap();
    let mut size = |region, max| {
        let view = viewer.view(region, max, &DecodeControl::new()).unwrap();
        (view.width, view.height)
    };
    let all = Region::new(0, 0, u32::MAX, u32::MAX);
    assert_eq!(size(all, (1300, 0)), (1300, 800));
    assert_eq!(
        size(Region::new(2590, 1590, u32::MAX, u32::MAX), (0, 0)),
        (10, 10)
    );
    assert_eq!(size(Region::new(WIDTH, 0, 10, 10), (0, 0)), (0, 0));
    assert_eq!(
        size(Region::new(u32::MAX, u32::MAX, 10, 10), (0, 0)),
        (0, 0)
    );

    // The limits are for a part and for the view, not for the photo.
    let options = Options::new().with_max_pixels(u64::from(TILE.0 * TILE.1));
    let mut viewer = Viewer::open_with_options(bytes, options).unwrap();
    let control = DecodeControl::new();
    assert!(viewer.view(all, (900, 800), &control).is_ok());
    let large = viewer.view(all, (0, 0), &control);
    assert!(matches!(large, Err(Error::LimitExceeded(_))));

    assert!(Viewer::open(b"not a photo".to_vec()).is_err());
}
