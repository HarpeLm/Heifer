//! Integration tests for ROI region decoding, cancellation/progress controls, configurable HDR
//! tone-mapping & Display P3 output, and lossless ISOBMFF metadata remuxing.

#[cfg(all(feature = "heic", feature = "heic-encoder", feature = "color"))]
use std::io::{self, Cursor, Read, Seek, SeekFrom};
#[cfg(all(feature = "heic", feature = "heic-encoder"))]
use std::sync::{Arc, Mutex};

#[cfg(feature = "metadata")]
use heifer::strip_exif_gps;
#[cfg(all(feature = "heic", feature = "heic-encoder"))]
use heifer::{
    DecodeControl, DecodeProgress, Error, MetadataAction, MetadataPatch, Options, PreviewOptions,
    ReadError, Region, remux_metadata,
};
use heifer::{HdrImage, ToneMapCurve};

#[cfg(all(feature = "heic", feature = "heic-encoder", feature = "color"))]
struct CountingReader<R> {
    inner: R,
    bytes_read: usize,
}

#[cfg(all(feature = "heic", feature = "heic-encoder", feature = "color"))]
impl<R> CountingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            bytes_read: 0,
        }
    }
}

#[cfg(all(feature = "heic", feature = "heic-encoder", feature = "color"))]
impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes_read += n;
        Ok(n)
    }
}

#[cfg(all(feature = "heic", feature = "heic-encoder", feature = "color"))]
impl<R: Seek> Seek for CountingReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Builds a synthetic little-endian TIFF EXIF buffer containing IFD0 (`Make`, `Orientation`,
/// optional `GPSInfo` IFD with ASCII + RATIONAL coordinates) and `ExifIFD` (`DateTimeOriginal`).
#[cfg(feature = "metadata")]
fn sample_exif_with_gps(make: &[u8; 6], include_gps: bool) -> Vec<u8> {
    // Layout:
    //   0..8:    "II*\0" + offset 8
    //   8..:     IFD0 (3 or 4 entries) + next_ifd(0)
    let entry_count: u16 = if include_gps { 4 } else { 3 };
    let ifd0_size = 2 + usize::from(entry_count) * 12 + 4;
    let make_off = 8 + ifd0_size; // 6 bytes "Canon\0"
    let exif_ifd_off = make_off + 6; // 1 entry -> 2 + 12 + 4 = 18 bytes
    let dt_off = exif_ifd_off + 18; // 20 bytes "2026:12:06 10:00:00\0"
    let gps_ifd_off = dt_off + 20; // 2 entries -> 2 + 24 + 4 = 30 bytes
    let gps_lat_off = gps_ifd_off + 30; // 24 bytes (3 rationals)

    let total_len = if include_gps {
        gps_lat_off + 24
    } else {
        gps_ifd_off
    };
    let mut tiff = vec![0u8; total_len];
    tiff[0..4].copy_from_slice(b"II*\0");
    tiff[4..8].copy_from_slice(&8u32.to_le_bytes());

    let mut pos = 8;
    let write_entry = |buf: &mut [u8], at: usize, tag: u16, kind: u16, count: u32, val: u32| {
        buf[at..at + 2].copy_from_slice(&tag.to_le_bytes());
        buf[at + 2..at + 4].copy_from_slice(&kind.to_le_bytes());
        buf[at + 4..at + 8].copy_from_slice(&count.to_le_bytes());
        buf[at + 8..at + 12].copy_from_slice(&val.to_le_bytes());
    };
    tiff[pos..pos + 2].copy_from_slice(&entry_count.to_le_bytes());
    pos += 2;
    write_entry(&mut tiff, pos, 0x010F, 2, 6, make_off as u32); // Make
    pos += 12;
    write_entry(&mut tiff, pos, 0x0112, 3, 1, 1); // Orientation = 1
    pos += 12;
    write_entry(&mut tiff, pos, 0x8769, 4, 1, exif_ifd_off as u32); // ExifIFD
    pos += 12;
    if include_gps {
        write_entry(&mut tiff, pos, 0x8825, 4, 1, gps_ifd_off as u32); // GPS_IFD
        pos += 12;
    }
    tiff[pos..pos + 4].copy_from_slice(&0u32.to_le_bytes()); // next_ifd

    tiff[make_off..make_off + 6].copy_from_slice(make);

    // ExifIFD: DateTimeOriginal (0x9003)
    tiff[exif_ifd_off..exif_ifd_off + 2].copy_from_slice(&1u16.to_le_bytes());
    write_entry(&mut tiff, exif_ifd_off + 2, 0x9003, 2, 20, dt_off as u32);
    tiff[dt_off..dt_off + 20].copy_from_slice(b"2026:12:06 10:00:00\0");

    if include_gps {
        tiff[gps_ifd_off..gps_ifd_off + 2].copy_from_slice(&2u16.to_le_bytes());
        // GPSLatitudeRef = "N\0" (inline)
        let n_val = u32::from_le_bytes([b'N', 0, 0, 0]);
        write_entry(&mut tiff, gps_ifd_off + 2, 0x0001, 2, 2, n_val);
        // GPSLatitude = 48 deg 51 min 29 sec (out-of-line 3 RATIONALs)
        write_entry(
            &mut tiff,
            gps_ifd_off + 14,
            0x0002,
            5,
            3,
            gps_lat_off as u32,
        );
        let rationals = [48u32, 1, 51, 1, 29, 1];
        for (i, r) in rationals.iter().enumerate() {
            tiff[gps_lat_off + i * 4..gps_lat_off + (i + 1) * 4].copy_from_slice(&r.to_le_bytes());
        }
    }
    tiff
}

#[test]
fn tone_map_curves_and_display_p3_behavior() {
    let hdr = HdrImage::new(
        4,
        1,
        8.0,
        vec![
            0.0, 0.0, 0.0, // black
            0.5, 0.5, 0.5, // neutral mid-gray
            1.0, 0.0, 0.0, // sRGB primary red
            8.0, 4.0, 2.0, // bright highlight (orange-warm, 4:2:1 ratio)
        ],
    );

    let curves = [
        ToneMapCurve::SoftShoulder,
        ToneMapCurve::Reinhard,
        ToneMapCurve::Aces,
        ToneMapCurve::Hable,
    ];
    let mut peak_outputs = Vec::new();
    for curve in curves {
        let mapped = hdr.tone_map_with(1.0, curve);
        assert_eq!(mapped.width, 4);
        assert_eq!(mapped.height, 1);
        for &v in &mapped.data {
            assert!(
                v.is_finite() && (0.0..=1.0001).contains(&v),
                "{curve:?}: {v}"
            );
        }
        // Highlight hue ratio (4:2:1) is preserved cleanly.
        let (r, g, b) = (mapped.data[9], mapped.data[10], mapped.data[11]);
        assert!((r - 2.0 * g).abs() < 1e-4 && (g - 2.0 * b).abs() < 1e-4);
        peak_outputs.push(r);

        // White/gray balance preserved in Display P3 output.
        let p3 = hdr.to_display_p3_rgba8_with(curve);
        let srgb = hdr.to_srgb_rgba8_with(curve);
        assert_eq!(p3.data[0..4], [0, 0, 0, 255]);
        // Neutral gray maps to identical R=G=B in both sRGB and Display P3 (D65 white).
        assert_eq!(p3.data[4], p3.data[5]);
        assert_eq!(p3.data[5], p3.data[6]);
        assert!((i16::from(p3.data[4]) - i16::from(srgb.data[4])).abs() <= 1);
    }

    // sRGB pure red [1.0, 0, 0] in Display P3 without highlight shoulder (~234, 51, 35) vs
    // with 8x highlight shoulder (~207, 44, 30).
    let sdr_red = HdrImage::new(1, 1, 1.0, vec![1.0, 0.0, 0.0]);
    let p3_sdr_red = sdr_red.to_display_p3_rgba8();
    assert_eq!(p3_sdr_red.data, [234, 51, 35, 255]);
    let p3_hdr_red = &hdr.to_display_p3_rgba8().data[8..12];
    assert_eq!(p3_hdr_red, &[207, 44, 30, 255]);

    // 10-bit Display P3 encoding honors requested bit depth cleanly.
    let p3_10 = hdr.to_display_p3(10);
    assert_eq!(p3_10.bit_depth, 10);
    assert_eq!(p3_10.data[3], 1023);
    assert_eq!(p3_10.data[4], p3_10.data[5]);

    // Check SoftShoulder still matches legacy tone_map(1.0) identically.
    assert_eq!(
        hdr.tone_map(1.0),
        hdr.tone_map_with(1.0, ToneMapCurve::SoftShoulder)
    );
}

#[cfg(feature = "metadata")]
#[test]
fn strip_exif_gps_preserves_other_tags_and_scrubs_payload() {
    let tiff = sample_exif_with_gps(b"Canon\0", true);
    let parsed_before = heifer::Exif::parse(&tiff).unwrap();
    assert!(parsed_before.has_gps());
    assert_eq!(parsed_before.make(), Some("Canon"));
    assert_eq!(parsed_before.orientation(), Some(1));
    assert_eq!(parsed_before.date_time(), Some("2026:12:06 10:00:00"));

    let cleaned = strip_exif_gps(&tiff).unwrap();
    let parsed_after = heifer::Exif::parse(&cleaned).unwrap();
    assert!(!parsed_after.has_gps());
    assert_eq!(parsed_after.make(), Some("Canon"));
    assert_eq!(parsed_after.orientation(), Some(1));
    assert_eq!(parsed_after.date_time(), Some("2026:12:06 10:00:00"));
    // Non-GPS EXIF remains idempotent.
    assert_eq!(strip_exif_gps(&cleaned).unwrap(), cleaned);
}

#[cfg(all(feature = "heic", feature = "heic-encoder"))]
fn encode_test_heic_tile(width: u32, height: u32, seed: u8) -> Vec<u8> {
    use heifer::{EncodeOptions, encode_rgba8};
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            let r = seed.wrapping_add((x * 5) as u8);
            let g = seed.wrapping_add((y * 7) as u8);
            let b = seed.wrapping_add(((x + y) * 3) as u8);
            data.extend_from_slice(&[r, g, b, 255]);
        }
    }
    encode_rgba8(width, height, &data, &EncodeOptions::default()).unwrap()
}

/// Builds a 3×2 HEIC grid of 64×64 tiles (`grid_output` 180×116, optional `clap` + `irot` + `imir`)
/// directly using `heifer_isobmff` + encoded HEVC tile bitstreams.
#[cfg(all(feature = "heic", feature = "heic-encoder"))]
fn build_transformed_heic_grid(rotate: Option<u8>, mirror: Option<bool>, clap: bool) -> Vec<u8> {
    use heifer_isobmff::HeifFile;
    use heifer_isobmff::boxes::Property;
    use heifer_isobmff::writer::{HeifWriter, ImageSpec};

    let mut tile_files = Vec::new();
    for i in 0..6u8 {
        let bytes = encode_test_heic_tile(64, 64, 20 + i * 35);
        tile_files.push(bytes);
    }

    let parsed: Vec<HeifFile<'_>> = tile_files
        .iter()
        .map(|b| HeifFile::parse(b).unwrap())
        .collect();
    let mut writer = HeifWriter::new();
    let mut tile_ids = Vec::new();
    for f in &parsed {
        let cfg = f.hevc_config(f.primary_id).unwrap().unwrap();
        let data = f.item_data(f.primary_id).unwrap();
        let mut slices = Vec::new();
        let mut cur = &data[..];
        while cur.len() >= 4 {
            let len = u32::from_be_bytes(cur[..4].try_into().unwrap()) as usize;
            slices.push(cur[4..4 + len].to_vec());
            cur = &cur[4 + len..];
        }
        let mut spec = ImageSpec::new(64, 64, cfg.clone(), &slices);
        spec.hidden = true;
        let tid = writer.add_image(&spec);
        tile_ids.push(tid);
    }
    let grid = writer.add_grid(2, 3, 180, 116, &tile_ids, None, None);
    writer.set_primary(grid);
    let base_bytes = writer.finish();

    // If transforms requested, build with `HeifWriter` raw properties via `meta`? Or append `ipco`
    // boxes directly via a small container patch! Actually let's check if we need transforms:
    if !clap && rotate.is_none() && mirror.is_none() {
        return base_bytes;
    }

    // Patch `ipco` & `ipma` on the generated `meta` cleanly by inserting `clap`/`irot`/`imir`
    // boxes via a tiny helper so we test full D4 + clap fusion end-to-end!
    let _ = Property::Rotation;
    inject_transforms(&base_bytes, grid, clap, rotate, mirror)
}

#[cfg(all(feature = "heic", feature = "heic-encoder"))]
fn inject_transforms(
    bytes: &[u8],
    item_id: u32,
    clap: bool,
    rotate: Option<u8>,
    mirror: Option<bool>,
) -> Vec<u8> {
    use heifer_isobmff::{BoxIter, HeifFile};
    // Parse existing `HeifFile`, inject property boxes at end of `ipco` and link in `ipma`!
    // Even simpler: find `ipco` and `ipma` inside `meta` -> append property bytes and append
    // entries to `ipma`, then remux (`remux_metadata` won't rewrite `iprp`, so we rebuild the
    // small `meta` + shift `iloc`!). Or easier: `HeifWriter::new()` built our file cleanly:
    // update `ipco` + `ipma` inside `meta` directly and fix `iloc` offsets by delta!
    let mut new_props: Vec<Vec<u8>> = Vec::new();
    let wrap_box = |tag: &[u8; 4], payload: &[u8]| -> Vec<u8> {
        let mut b = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(tag);
        b.extend_from_slice(payload);
        b
    };
    if clap {
        // 150x92 centered in 180x116 => h_off = 0, v_off = 0
        let mut p = Vec::new();
        for v in [150u32, 1, 92, 1, 0, 1, 0, 1] {
            p.extend_from_slice(&v.to_be_bytes());
        }
        new_props.push(wrap_box(b"clap", &p));
    }
    if let Some(q) = rotate {
        new_props.push(wrap_box(b"irot", &[q & 3]));
    }
    if let Some(tb) = mirror {
        new_props.push(wrap_box(b"imir", &[u8::from(tb)]));
    }

    let file = HeifFile::parse(bytes).unwrap();
    let existing_prop_count = file.properties.len() as u8;

    // Locate `meta` and `mdat` in `bytes`.
    let boxes: Vec<_> = BoxIter::new(bytes).map(|r| r.unwrap()).collect();
    let meta = boxes
        .iter()
        .find(|b| &b.header.box_type.0 == b"meta")
        .unwrap();
    let mdat = boxes
        .iter()
        .find(|b| &b.header.box_type.0 == b"mdat")
        .unwrap();

    let mut new_ipco = Vec::new();
    let mut new_ipma = Vec::new();
    for c in BoxIter::new(&meta.content[4..]).map(|r| r.unwrap()) {
        if &c.header.box_type.0 == b"iprp" {
            for p in BoxIter::new(c.content).map(|r| r.unwrap()) {
                if &p.header.box_type.0 == b"ipco" {
                    let mut body = p.content.to_vec();
                    for np in &new_props {
                        body.extend_from_slice(np);
                    }
                    new_ipco = wrap_box(b"ipco", &body);
                } else if &p.header.box_type.0 == b"ipma" {
                    // `HeifWriter` generates v0 flags=0, u32 entry count, u16 item_id, u8 count,
                    // u8 entries.
                    let mut body = p.content.to_vec();
                    let count = u32::from_be_bytes(body[4..8].try_into().unwrap()) + 1;
                    body[4..8].copy_from_slice(&count.to_be_bytes());
                    body.extend_from_slice(&(item_id as u16).to_be_bytes());
                    body.push(new_props.len() as u8);
                    for i in 0..new_props.len() {
                        body.push(0x80 | (existing_prop_count + 1 + i as u8));
                    }
                    new_ipma = wrap_box(b"ipma", &body);
                }
            }
        }
    }
    let mut new_iprp = Vec::new();
    new_iprp.extend_from_slice(&new_ipco);
    new_iprp.extend_from_slice(&new_ipma);
    let new_iprp = wrap_box(b"iprp", &new_iprp);

    let mut meta_children = Vec::new();
    meta_children.extend_from_slice(&meta.content[..4]); // version + flags
    for c in BoxIter::new(&meta.content[4..]).map(|r| r.unwrap()) {
        if &c.header.box_type.0 == b"iprp" {
            meta_children.extend_from_slice(&new_iprp);
        } else {
            let end = c.offset + c.header.header_size as usize + c.content.len();
            meta_children.extend_from_slice(&meta.content[4..][c.offset..end]);
        }
    }
    let new_meta = wrap_box(b"meta", &meta_children);
    let delta =
        new_meta.len() as isize - (meta.header.header_size as usize + meta.content.len()) as isize;

    // Rebuild full `meta` with adjusted `iloc` v0 offsets (+delta).
    let mut final_children = Vec::new();
    final_children.extend_from_slice(&new_meta[8..12]);
    for c in BoxIter::new(&new_meta[12..]).map(|r| r.unwrap()) {
        if &c.header.box_type.0 == b"iloc" {
            let mut iloc = c.content.to_vec();
            let item_count = u16::from_be_bytes(iloc[6..8].try_into().unwrap()) as usize;
            let mut pos = 8;
            for _ in 0..item_count {
                pos += 4; // id + data_ref
                let ext_count = u16::from_be_bytes(iloc[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                for _ in 0..ext_count {
                    let old_off =
                        u32::from_be_bytes(iloc[pos..pos + 4].try_into().unwrap()) as isize;
                    let new_off = (old_off + delta) as u32;
                    iloc[pos..pos + 4].copy_from_slice(&new_off.to_be_bytes());
                    pos += 8;
                }
            }
            final_children.extend_from_slice(&wrap_box(b"iloc", &iloc));
        } else {
            let end = c.offset + c.header.header_size as usize + c.content.len();
            final_children.extend_from_slice(&new_meta[12..][c.offset..end]);
        }
    }
    let final_meta = wrap_box(b"meta", &final_children);
    let ftyp = &bytes[..meta.offset];
    let mdat_raw = &bytes[mdat.offset..];
    [ftyp, &final_meta, mdat_raw].concat()
}

#[cfg(all(feature = "heic", feature = "heic-encoder", feature = "color"))]
#[test]
fn region_decode_matches_full_crop_across_transforms_and_reader_skips_tiles() {
    use heifer::{
        decode, decode_reader_region, decode_reader_region_rgba8, decode_reader_region_srgb_rgba8,
        decode_region, decode_region_rgba8, decode_region_srgb, decode_region_srgb_rgba8,
        decode_rgba8, decode_srgb, decode_srgb_rgba8,
    };

    for (clap, irot, imir) in [
        (false, None, None),
        (true, None, None),
        (false, Some(1), None),
        (false, Some(2), None),
        (true, Some(3), Some(true)),
        (true, Some(1), Some(false)),
    ] {
        let heic = build_transformed_heic_grid(irot, imir, clap);
        let full = decode(&heic).unwrap();
        let full_rgba8 = decode_rgba8(&heic, &Options::default()).unwrap();
        let full_srgb = decode_srgb(&heic).unwrap();
        let full_srgb8 = decode_srgb_rgba8(&heic, &Options::default()).unwrap();

        // Pick a non-tile-aligned region in the top-left corner and bottom-right corner.
        let regions = [
            Region::new(5, 7, 45, 39),
            Region::new(
                full.width.saturating_sub(50),
                full.height.saturating_sub(42),
                45,
                39,
            ),
            // Clamped past bottom-right edge
            Region::new(full.width - 20, full.height - 15, 60, 40),
        ];

        for region in regions {
            let roi = decode_region(&heic, region).unwrap();
            let expected = full.crop(region.x, region.y, region.width, region.height);
            assert_eq!(
                roi, expected,
                "clap={clap} irot={irot:?} imir={imir:?} region={region:?}"
            );

            assert_eq!(
                decode_region_rgba8(&heic, region, &Options::default()).unwrap(),
                full_rgba8.crop(region.x, region.y, region.width, region.height)
            );
            assert_eq!(
                decode_region_srgb(&heic, region).unwrap(),
                full_srgb.crop(region.x, region.y, region.width, region.height)
            );
            assert_eq!(
                decode_region_srgb_rgba8(&heic, region, &Options::default()).unwrap(),
                full_srgb8.crop(region.x, region.y, region.width, region.height)
            );

            // Reader ROI produces identical pixels while reading far fewer bytes than the full
            // image when only 1 tile intersects!
            let mut full_reader = CountingReader::new(Cursor::new(&heic));
            let _ = heifer::decode_reader(&mut full_reader).unwrap();

            let mut roi_reader = CountingReader::new(Cursor::new(&heic));
            let reader_roi = decode_reader_region(&mut roi_reader, region).unwrap();
            assert_eq!(reader_roi, expected);
            assert!(
                roi_reader.bytes_read < full_reader.bytes_read,
                "expected ROI reader ({}) to read fewer bytes than full reader ({})",
                roi_reader.bytes_read,
                full_reader.bytes_read
            );

            assert_eq!(
                decode_reader_region_rgba8(Cursor::new(&heic), region, &Options::default())
                    .unwrap(),
                full_rgba8.crop(region.x, region.y, region.width, region.height)
            );
            assert_eq!(
                decode_reader_region_srgb_rgba8(Cursor::new(&heic), region, &Options::default())
                    .unwrap(),
                full_srgb8.crop(region.x, region.y, region.width, region.height)
            );
        }

        // Completely out-of-bounds or zero-sized region yields empty without error.
        let oob = decode_region(&heic, Region::new(full.width + 10, 0, 32, 32)).unwrap();
        assert_eq!((oob.width, oob.height), (0, 0));

        // Large-grid simulation: full grid is 180*116 = 20,880 px (> max_pixels = 8192), while a
        // single 64x64 tile (4096 px) and 40x40 ROI (1600 px) fit under max_pixels = 8192!
        let small_opts = Options::new().with_max_pixels(8192);
        assert!(heifer::decode_with_options(&heic, &small_opts).is_err());
        let roi_ok =
            heifer::decode_region_with_options(&heic, Region::new(10, 10, 40, 40), &small_opts)
                .unwrap();
        assert_eq!(roi_ok, full.crop(10, 10, 40, 40));
    }
}

#[cfg(all(feature = "heic", feature = "heic-encoder"))]
#[test]
fn cancellation_and_progress_for_grids_preview_and_sequences() {
    use heifer::{
        decode_preview_rgba8_with_control, decode_reader_with_control, decode_region_with_control,
        decode_sequence_with_control, decode_with_control,
    };

    let heic = build_transformed_heic_grid(None, None, false);

    // 1. Pre-cancelled token immediately errors without decoding.
    let precancel = DecodeControl::new();
    precancel.cancel();
    assert!(matches!(
        decode_with_control(&heic, &Options::default(), &precancel),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        decode_reader_with_control(Cursor::new(&heic), &Options::default(), &precancel),
        Err(ReadError::Heif(Error::Cancelled))
    ));
    assert!(matches!(
        decode_preview_rgba8_with_control(&heic, &PreviewOptions::default(), &precancel),
        Err(Error::Cancelled)
    ));

    // 2. Monotonic progress across sequential (1 thread) and parallel (4 threads) grid decode.
    for threads in [1, 4] {
        let log = Arc::new(Mutex::new(Vec::<DecodeProgress>::new()));
        let log_clone = Arc::clone(&log);
        let ctl = DecodeControl::new().with_progress(move |p| {
            log_clone.lock().unwrap().push(p);
        });
        let opts = Options::new().with_max_threads(threads);
        let img =
            decode_region_with_control(&heic, Region::new(0, 0, 180, 116), &opts, &ctl).unwrap();
        assert_eq!((img.width, img.height), (180, 116));
        let events = log.lock().unwrap();
        assert_eq!(events.len(), 6);
        assert!(events.iter().all(|p| p.total == 6));
        // Threads may report in another order than they finish.
        assert_eq!(events.iter().map(|p| p.completed).max(), Some(6));
    }

    // 3. Cancel mid-decode inside progress callback (single-threaded ensures exact stop after 1 tile).
    let ctl = DecodeControl::new();
    let ctl_cb = ctl.clone();
    let calls = Arc::new(Mutex::new(0usize));
    let calls_cb = Arc::clone(&calls);
    let ctl = ctl.with_progress(move |_p| {
        let mut n = calls_cb.lock().unwrap();
        *n += 1;
        ctl_cb.cancel();
    });
    let res = decode_region_with_control(
        &heic,
        Region::new(0, 0, 180, 116),
        &Options::new().with_max_threads(1),
        &ctl,
    );
    assert!(matches!(res, Err(Error::Cancelled)));
    assert_eq!(*calls.lock().unwrap(), 1);

    // 4. Sequence progress & mid-sequence cancellation on `tests/data/bframes.mp4`.
    let seq_path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/bframes.mp4");
    let seq_bytes = std::fs::read(seq_path).unwrap();
    let seq_events = Arc::new(Mutex::new(Vec::<DecodeProgress>::new()));
    let seq_events_cb = Arc::clone(&seq_events);
    let seq_ctl = DecodeControl::new().with_progress(move |p| {
        seq_events_cb.lock().unwrap().push(p);
    });
    let frames: Vec<_> =
        decode_sequence_with_control(&seq_bytes, &Options::new().with_max_threads(2), &seq_ctl)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
    assert_eq!(frames.len(), 24);
    assert_eq!(seq_events.lock().unwrap().len(), 24);
    assert_eq!(seq_events.lock().unwrap().last().unwrap().completed, 24);

    // Cancel after 3rd frame.
    let seq_cancel = DecodeControl::new();
    let mut iter =
        decode_sequence_with_control(&seq_bytes, &Options::new().with_max_threads(1), &seq_cancel)
            .unwrap();
    assert!(iter.next().unwrap().is_ok());
    assert!(iter.next().unwrap().is_ok());
    assert!(iter.next().unwrap().is_ok());
    seq_cancel.cancel();
    assert!(matches!(iter.next(), Some(Err(Error::Cancelled))));
}

/// Frames count three times: in the decoder, as references and as images.
#[cfg(all(feature = "heic", feature = "heic-encoder"))]
#[test]
fn sequences_follow_the_memory_budget() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/bframes.mp4");
    let bytes = std::fs::read(path).unwrap();
    let info = heifer::read_sequence(&bytes).unwrap().unwrap();
    let frame = u64::from(info.width) * u64::from(info.height) * 8;
    let decode = |budget: u64| {
        let options = Options::new().with_max_memory_bytes(budget);
        heifer::decode_sequence_with_options(&bytes, &options)?.collect::<Result<Vec<_>, _>>()
    };
    assert_eq!(decode(4 * frame).unwrap().len(), 24);
    assert!(decode(2 * frame).is_err());
}

#[cfg(all(feature = "heic", feature = "heic-encoder", feature = "metadata"))]
#[test]
fn lossless_metadata_remux_preserves_pixels_across_single_grid_and_sequence() {
    use heifer::{
        EncodeOptions, Image, decode, encode_rgba8, encode_sequence, read_iptc, read_metadata,
    };

    let tiff_with_gps = sample_exif_with_gps(b"Canon\0", true);
    let tiff_new = sample_exif_with_gps(b"Nikon\0", false);
    let xmp_secret = b"<?xpacket?><xmp:SecretLocationToken>PARIS_EIFEL</xmp:SecretLocationToken>";
    let xmp_clean = b"<?xpacket?><xmp:Creator>Clean Studio</xmp:Creator>";
    let iptc_old = [0x1C, 2, 80, 0, 6, b'S', b'e', b'c', b'r', b'e', b't'];
    let iptc_new = [0x1C, 2, 80, 0, 5, b'C', b'l', b'e', b'a', b'n'];

    // 1. Single HEIC initially with NO metadata -> add EXIF+GPS, XMP, IPTC -> strip GPS -> replace/remove.
    let img_rgba: Vec<u8> = (0..64 * 48)
        .flat_map(|i| [(i % 251) as u8, ((i * 3) % 251) as u8, 120, 255])
        .collect();
    let plain_heic = encode_rgba8(64, 48, &img_rgba, &EncodeOptions::default()).unwrap();
    let expected_pixels = decode(&plain_heic).unwrap();

    let with_meta = remux_metadata(
        &plain_heic,
        &MetadataPatch::new()
            .with_exif(MetadataAction::Replace(&tiff_with_gps))
            .with_xmp(MetadataAction::Replace(xmp_secret))
            .with_iptc(MetadataAction::Replace(&iptc_old)),
    )
    .unwrap();
    assert_eq!(decode(&with_meta).unwrap(), expected_pixels);
    let md = read_metadata(&with_meta).unwrap();
    assert_eq!(md.exif.as_deref(), Some(&tiff_with_gps[..]));
    assert!(md.exif_fields().unwrap().has_gps());
    assert_eq!(md.xmp.as_deref(), Some(&xmp_secret[..]));
    assert_eq!(
        read_iptc(&with_meta).unwrap().as_deref(),
        Some(&iptc_old[..])
    );

    // Strip GPS only -> Camera Make/DateTime & XMP & IPTC preserved, GPS gone + pixels bit-identical.
    let gps_stripped =
        remux_metadata(&with_meta, &MetadataPatch::new().with_strip_gps(true)).unwrap();
    assert_eq!(decode(&gps_stripped).unwrap(), expected_pixels);
    let md2 = read_metadata(&gps_stripped).unwrap();
    let exif2 = md2.exif_fields().unwrap();
    assert!(!exif2.has_gps());
    assert_eq!(exif2.make(), Some("Canon"));
    assert_eq!(exif2.date_time(), Some("2026:12:06 10:00:00"));
    assert_eq!(md2.xmp.as_deref(), Some(&xmp_secret[..]));

    // Remove XMP and replace EXIF + IPTC -> verify deleted XMP secret bytes do NOT remain in mdat!
    let updated = remux_metadata(
        &gps_stripped,
        &MetadataPatch::new()
            .with_exif(MetadataAction::Replace(&tiff_new))
            .with_xmp(MetadataAction::Remove)
            .with_iptc(MetadataAction::Replace(&iptc_new)),
    )
    .unwrap();
    assert_eq!(decode(&updated).unwrap(), expected_pixels);
    let md3 = read_metadata(&updated).unwrap();
    assert_eq!(md3.exif_fields().unwrap().make(), Some("Nikon"));
    assert_eq!(md3.xmp, None);
    assert_eq!(read_iptc(&updated).unwrap().as_deref(), Some(&iptc_new[..]));
    assert!(
        !updated
            .windows(b"PARIS_EIFEL".len())
            .any(|w| w == b"PARIS_EIFEL"),
        "removed XMP bytes must be scrubbed from container"
    );
    assert!(
        !updated.windows(6).any(|w| w == b"Canon\0"),
        "replaced EXIF bytes must be scrubbed from container"
    );

    // 2. Grid HEIC remux preserves pixels bit-for-bit.
    let grid_heic = build_transformed_heic_grid(Some(1), None, true);
    let grid_pixels = decode(&grid_heic).unwrap();
    let grid_remuxed = remux_metadata(
        &grid_heic,
        &MetadataPatch::new()
            .with_exif(MetadataAction::Replace(&tiff_with_gps))
            .with_xmp(MetadataAction::Replace(xmp_clean)),
    )
    .unwrap();
    assert_eq!(decode(&grid_remuxed).unwrap(), grid_pixels);
    let gmd = read_metadata(&grid_remuxed).unwrap();
    assert!(gmd.exif_fields().unwrap().has_gps());
    assert_eq!(gmd.xmp.as_deref(), Some(&xmp_clean[..]));

    // 3. Sequence (.heics) remux updates `moov` chunk offsets (`stco`) cleanly while keeping all
    //    sequence frames bit-identical!
    let frame1_u16 = Image::new(
        64,
        48,
        8,
        false,
        img_rgba.iter().map(|&v| u16::from(v)).collect(),
    );
    let frame2_u16 = Image::new(
        64,
        48,
        8,
        false,
        img_rgba
            .iter()
            .map(|&b| u16::from(b.wrapping_add(17)))
            .collect(),
    );
    let seq_heic = encode_sequence(
        &[frame1_u16, frame2_u16],
        &[0.1, 0.1],
        &EncodeOptions::default(),
    )
    .unwrap();
    let orig_seq_frames: Vec<_> = heifer::decode_sequence(&seq_heic)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let seq_remuxed = remux_metadata(
        &seq_heic,
        &MetadataPatch::new()
            .with_exif(MetadataAction::Replace(&tiff_with_gps))
            .with_xmp(MetadataAction::Replace(xmp_clean)),
    )
    .unwrap();
    let remuxed_seq_frames: Vec<_> = heifer::decode_sequence(&seq_remuxed)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(remuxed_seq_frames, orig_seq_frames);
    assert_eq!(
        read_metadata(&seq_remuxed).unwrap().xmp.as_deref(),
        Some(&xmp_clean[..])
    );
}

#[cfg(all(feature = "avif", feature = "avif-encoder", feature = "metadata"))]
#[test]
fn region_and_metadata_remux_work_on_avif() {
    use heifer::{
        EncodeCodec, EncodeOptions, MetadataAction, MetadataPatch, Region, decode, decode_region,
        encode_rgba8, read_metadata, remux_metadata,
    };

    let mut data = Vec::with_capacity(64 * 48 * 4);
    for i in 0..64 * 48 {
        data.extend_from_slice(&[(i % 255) as u8, ((i * 5) % 255) as u8, 40, 255]);
    }
    let opts = EncodeOptions::new().with_codec(EncodeCodec::Av1);
    let avif = encode_rgba8(64, 48, &data, &opts).unwrap();
    let full = decode(&avif).unwrap();
    assert_eq!(
        decode_region(&avif, Region::new(10, 12, 24, 18)).unwrap(),
        full.crop(10, 12, 24, 18)
    );

    let exif = sample_exif_with_gps(b"Fujif\0", true);
    let avif_with_meta = remux_metadata(
        &avif,
        &MetadataPatch::new().with_exif(MetadataAction::Replace(&exif)),
    )
    .unwrap();
    assert_eq!(decode(&avif_with_meta).unwrap(), full);
    assert!(
        read_metadata(&avif_with_meta)
            .unwrap()
            .exif_fields()
            .unwrap()
            .has_gps()
    );

    let avif_no_gps =
        remux_metadata(&avif_with_meta, &MetadataPatch::new().with_strip_gps(true)).unwrap();
    assert_eq!(decode(&avif_no_gps).unwrap(), full);
    assert!(
        !read_metadata(&avif_no_gps)
            .unwrap()
            .exif_fields()
            .unwrap()
            .has_gps()
    );
}

#[cfg(all(feature = "heic", feature = "heic-encoder", feature = "color"))]
#[test]
fn decode_display_p3_converts_srgb_and_preserves_p3_primaries() {
    use heifer::{EncodeOptions, decode_display_p3, decode_display_p3_rgba8, encode_rgba8};

    // Pure white and neutral gray map identically in Display P3 and sRGB; red shifts into P3.
    let mut pixels = Vec::with_capacity(64 * 64 * 4);
    for y in 0..64 {
        for _x in 0..64 {
            if y < 32 {
                pixels.extend_from_slice(&[255, 0, 0, 255]);
            } else {
                pixels.extend_from_slice(&[180, 180, 180, 255]);
            }
        }
    }
    let heic = encode_rgba8(64, 64, &pixels, &EncodeOptions::default()).unwrap();
    let p3_8 = decode_display_p3_rgba8(&heic, &Options::default()).unwrap();
    let p3_16 = decode_display_p3(&heic).unwrap();
    assert_eq!((p3_8.width, p3_8.height, p3_8.bit_depth), (64, 64, 8));
    assert_eq!((p3_16.width, p3_16.height, p3_16.bit_depth), (64, 64, 8));

    // Top row (pure red converted from sRGB -> Display P3): R drops from ~255 into ~225..245 and
    // G rises into ~35..75 because Display P3's red primary is wider.
    let top = &p3_8.data[4 * 32..4 * 33];
    assert!(top[0] > 210 && top[0] < 248 && top[1] > 25, "got {top:?}");
    // Neutral gray stays balanced R ~= G ~= B.
    let bot = &p3_8.data[48 * 64 * 4..48 * 64 * 4 + 4];
    assert!(
        (i16::from(bot[0]) - i16::from(bot[1])).abs() <= 2
            && (i16::from(bot[1]) - i16::from(bot[2])).abs() <= 2,
        "neutral gray distorted: {bot:?}"
    );
}
