//! Decoding from a reader gives exactly what decoding from a slice gives.

use std::io::{Cursor, Read, Seek, SeekFrom};

/// Every HEIF fixture available locally, plus one encoded here so the test always runs.
fn files() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    for dir in [root.clone(), root.join("real")] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if matches!(ext, "heic" | "heif" | "hif" | "avci") {
                out.push((path.display().to_string(), std::fs::read(&path).unwrap()));
            }
        }
    }
    let rgba: Vec<u8> = (0..700 * 600 * 4).map(|i| (i % 251) as u8).collect();
    let encoded = heifer::encode_rgba8(700, 600, &rgba, &Default::default()).unwrap();
    out.push(("encoded grid with alpha and thumbnail".into(), encoded));
    out
}

#[test]
fn reader_and_slice_decode_identically() {
    let mut compared = 0;
    for (name, bytes) in files() {
        let from_slice = heifer::decode(&bytes);
        let from_reader = heifer::decode_reader(Cursor::new(&bytes));
        match (from_slice, from_reader) {
            (Ok(a), Ok(b)) => {
                assert_eq!(a, b, "{name}");
                compared += 1;
            }
            (Err(_), Err(_)) => {}
            (a, b) => panic!("{name}: slice {:?}, reader {:?}", a.err(), b.err()),
        }
        let rgba8_slice = heifer::decode_rgba8(&bytes, &heifer::Options::default());
        let rgba8_reader =
            heifer::decode_reader_rgba8(Cursor::new(&bytes), &heifer::Options::default());
        match (rgba8_slice, rgba8_reader) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "{name}: rgba8"),
            (Err(_), Err(_)) => {}
            (a, b) => panic!("{name}: rgba8 slice {:?}, reader {:?}", a.err(), b.err()),
        }
        let info = heifer::read_info(&bytes).ok();
        let info_reader = heifer::read_info_reader(Cursor::new(&bytes)).ok();
        assert_eq!(info, info_reader, "{name}: info");
        let meta = heifer::read_metadata(&bytes).ok();
        let meta_reader = heifer::read_metadata_reader(Cursor::new(&bytes)).ok();
        assert_eq!(meta, meta_reader, "{name}");
        let gm = heifer::read_gain_map(&bytes).ok();
        let gm_reader =
            heifer::read_gain_map_reader(Cursor::new(&bytes), &heifer::Options::default()).ok();
        assert_eq!(gm, gm_reader, "{name}: gain map");
    }
    assert!(compared >= 1);
}

#[test]
fn read_gain_map_reader_matches_slice_and_skips_primary_image_payload() {
    let (w, h) = (128u32, 96u32);
    let mut base_data = Vec::with_capacity((w * h * 4) as usize);
    let mut hdr_data = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let v = ((x * 2 + y) % 200 + 20) as u16;
            base_data.extend([v, v, v, 255]);
            let linear = (f32::from(v) / 255.0).powf(2.2).max(0.01);
            let boost = if x >= w / 2 { 4.0 } else { 1.0 };
            hdr_data.extend([linear * boost; 3]);
        }
    }
    let base = heifer::Image::new(w, h, 8, false, base_data);
    let hdr = heifer::HdrImage::new(w, h, 4.0, hdr_data);
    let heic = heifer::encode_hdr(
        &base,
        &hdr,
        &heifer::EncodeOptions::new()
            .with_quality(80)
            .with_speed(heifer::EncodeSpeed::Fast),
    )
    .unwrap();

    let from_slice = heifer::read_gain_map(&heic)
        .unwrap()
        .expect("tmap gain map");
    let mut reader = Failing {
        inner: Cursor::new(&heic),
        read: 0,
        limit: usize::MAX,
    };
    let from_reader = heifer::read_gain_map_reader(&mut reader, &heifer::Options::default())
        .unwrap()
        .expect("tmap gain map from reader");
    assert_eq!(from_slice, from_reader);
    assert!(
        reader.read < heic.len(),
        "expected read_gain_map_reader to skip the primary image payload (read {} of {} bytes)",
        reader.read,
        heic.len()
    );
}

/// A reader that fails after `limit` bytes.
struct Failing<'a> {
    inner: Cursor<&'a [u8]>,
    read: usize,
    limit: usize,
}

impl Read for Failing<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.read >= self.limit {
            return Err(std::io::Error::other("disk unplugged"));
        }
        let n = buf.len().min(self.limit - self.read);
        let n = self.inner.read(&mut buf[..n])?;
        self.read += n;
        Ok(n)
    }
}

impl Seek for Failing<'_> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

#[test]
fn failing_reader_returns_an_error() {
    let rgba = vec![200u8; 64 * 64 * 4];
    let bytes = heifer::encode_rgba8(64, 64, &rgba, &Default::default()).unwrap();
    for limit in (0..bytes.len()).step_by(7) {
        let make = || Failing {
            inner: Cursor::new(&bytes),
            read: 0,
            limit,
        };
        assert!(heifer::decode_reader(make()).is_err(), "limit {limit}");
        assert!(
            heifer::decode_reader_rgba8(make(), &heifer::Options::default()).is_err(),
            "rgba8 limit {limit}"
        );
        if limit < 12 {
            assert!(
                heifer::read_info_reader(make()).is_err(),
                "info limit {limit}"
            );
        }
    }
    // Truncated files: errors, never panics.
    for end in (0..bytes.len()).step_by(5) {
        assert!(
            heifer::decode_reader(Cursor::new(&bytes[..end])).is_err(),
            "end {end}"
        );
        assert!(
            heifer::decode_reader_rgba8(Cursor::new(&bytes[..end]), &heifer::Options::default())
                .is_err(),
            "rgba8 end {end}"
        );
        let _ = heifer::read_info_reader(Cursor::new(&bytes[..end]));
    }
}

fn bx(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
    let mut b = ((content.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend_from_slice(kind);
    b.extend_from_slice(content);
    b
}

/// Found by review: overlapping `iloc` extents (length 0 means "to the end of the file") were
/// each read into memory, N times the file for N extents of a few bytes each.
#[test]
fn overlapping_extents_are_not_read_many_times() {
    let extents: u16 = 1000;
    let mut iloc = vec![0, 0, 0, 0, 0x44, 0x00, 0, 1, 0, 1, 0, 0];
    iloc.extend_from_slice(&extents.to_be_bytes());
    for _ in 0..extents {
        iloc.extend_from_slice(&[0; 8]); // offset 0, length 0
    }
    let mut infe = vec![2, 0, 0, 0, 0, 1, 0, 0];
    infe.extend_from_slice(b"hvc1\0");
    let mut iinf = vec![0, 0, 0, 0, 0, 1];
    iinf.extend(bx(b"infe", &infe));
    let mut hdlr = vec![0; 8];
    hdlr.extend_from_slice(b"pict");
    hdlr.extend_from_slice(&[0; 13]);
    let mut meta = vec![0, 0, 0, 0];
    meta.extend(bx(b"hdlr", &hdlr));
    meta.extend(bx(b"pitm", &[0, 0, 0, 0, 0, 1]));
    meta.extend(bx(b"iinf", &iinf));
    meta.extend(bx(b"iloc", &iloc));
    let mut file = bx(b"ftyp", b"heic\0\0\0\0mif1heic");
    file.extend(bx(b"meta", &meta));

    let error = heifer::decode_reader(std::io::Cursor::new(&file)).unwrap_err();
    assert!(error.to_string().contains("twice the file"), "{error}");
}

#[test]
fn thumbnails_prefer_decodable_items_over_jpeg() {
    use heifer_hevc_enc::encoder::{EncoderConfig, Planes, encode_picture};
    use heifer_isobmff::boxes::HevcConfig;
    use heifer_isobmff::writer::{HeifWriter, ImageSpec};

    let encode_thumb = |w: u32, h: u32, luma: u8| {
        let y = vec![luma; (w * h) as usize];
        let c = vec![128u8; ((w / 2) * (h / 2)) as usize];
        encode_picture(
            w,
            h,
            Planes {
                y: &y,
                chroma: Some((&c, &c)),
            },
            &EncoderConfig::default(),
        )
        .unwrap()
    };

    let main = encode_thumb(64, 64, 120);
    let hevc_thumb = encode_thumb(32, 32, 200);
    let jpeg_placeholder = encode_thumb(16, 16, 60);

    fn spec(pic: &heifer_hevc_enc::encoder::EncodedPicture) -> ImageSpec<'_> {
        let cfg = HevcConfig::new(
            pic.profile_idc,
            pic.level_idc,
            pic.chroma_format,
            8,
            pic.parameter_sets.clone(),
        );
        ImageSpec::new(pic.width, pic.height, cfg, &pic.slices)
    }

    // File with a tiny `jpeg` thumbnail (16x16) and a larger `hvc1` thumbnail (32x32):
    // must pick the `hvc1` thumbnail.
    let mut writer = HeifWriter::new();
    let main_id = writer.add_image(&spec(&main));
    let mut jpeg_spec = spec(&jpeg_placeholder);
    jpeg_spec.hidden = true;
    let jpeg_id = writer.add_image(&jpeg_spec);
    let mut hevc_spec = spec(&hevc_thumb);
    hevc_spec.hidden = true;
    let hevc_id = writer.add_image(&hevc_spec);
    writer.add_reference(*b"thmb", jpeg_id, &[main_id]);
    writer.add_reference(*b"thmb", hevc_id, &[main_id]);
    writer.set_primary(main_id);
    let mut bytes = writer.finish();
    // Relabel the second `hvc1` infe entry (item `jpeg_id`) to `jpeg`.
    let first = bytes.windows(4).position(|w| w == b"hvc1").unwrap();
    let second = first
        + 4
        + bytes[first + 4..]
            .windows(4)
            .position(|w| w == b"hvc1")
            .unwrap();
    bytes[second..second + 4].copy_from_slice(b"jpeg");

    let slice_thumb = heifer::decode_thumbnail(&bytes).unwrap().unwrap();
    let reader_thumb = heifer::decode_thumbnail_reader(Cursor::new(&bytes))
        .unwrap()
        .unwrap();
    assert_eq!((slice_thumb.width, slice_thumb.height), (32, 32));
    assert_eq!(slice_thumb, reader_thumb);

    // File with ONLY a `jpeg` thumbnail: it is used, and here it is not JPEG data.
    let mut writer = HeifWriter::new();
    let main_id = writer.add_image(&spec(&main));
    let mut jpeg_spec = spec(&jpeg_placeholder);
    jpeg_spec.hidden = true;
    let jpeg_id = writer.add_image(&jpeg_spec);
    writer.add_reference(*b"thmb", jpeg_id, &[main_id]);
    writer.set_primary(main_id);
    let mut jpeg_only = writer.finish();
    let first = jpeg_only.windows(4).position(|w| w == b"hvc1").unwrap();
    let second = first
        + 4
        + jpeg_only[first + 4..]
            .windows(4)
            .position(|w| w == b"hvc1")
            .unwrap();
    jpeg_only[second..second + 4].copy_from_slice(b"jpeg");

    let refused = |error: heifer::Error| match error {
        #[cfg(feature = "jpeg")]
        heifer::Error::Jpeg(_) => true,
        heifer::Error::Unsupported(msg) => !cfg!(feature = "jpeg") && msg.contains("jpeg"),
        _ => false,
    };
    assert!(refused(heifer::decode_thumbnail(&jpeg_only).unwrap_err()));
    match heifer::decode_thumbnail_reader(Cursor::new(&jpeg_only)) {
        Err(heifer::ReadError::Heif(error)) => assert!(refused(error)),
        other => panic!("{other:?}"),
    }
}
