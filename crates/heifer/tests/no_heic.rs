//! Without the `heic` feature: HEIC files are a clear error, and AVIF files still decode.
#![cfg(not(feature = "heic"))]

fn load(name: &str) -> Option<Vec<u8>> {
    let path = format!("{}/../../tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let data = std::fs::read(&path).ok();
    if data.is_none() {
        eprintln!("skipping: {path} not found (run scripts/fetch-fixtures.sh)");
    }
    data
}

#[test]
fn heic_files_are_unsupported_but_readable() {
    for name in ["single_image.heic", "grid.heic", "alpha.heic"] {
        let Some(bytes) = load(name) else { continue };
        let error = heifer::decode(&bytes).unwrap_err();
        let ok = if cfg!(feature = "_heif") {
            matches!(&error, heifer::Error::Unsupported(what) if what.contains("`heic` feature"))
        } else {
            matches!(
                &error,
                heifer::Error::Unsupported(what)
                    if what.contains("`heic` feature") || what.contains("`heic` or `avif`")
            )
        };
        assert!(ok, "{name}: {error}");
        if cfg!(feature = "_heif") {
            assert!(heifer::read_info(&bytes).unwrap().width > 0, "{name}");
        } else {
            assert!(matches!(
                heifer::read_info(&bytes),
                Err(heifer::Error::Unsupported(_))
            ));
        }
    }
}

#[test]
fn heic_sequences_are_unsupported() {
    let Some(bytes) = load("sea1_animation.heic") else {
        return;
    };
    let error = match heifer::decode_sequence(&bytes) {
        Ok(mut frames) => frames.next().unwrap().unwrap_err(),
        Err(e) => e,
    };
    assert!(matches!(error, heifer::Error::Unsupported(_)), "{error}");
}

#[cfg(feature = "avif")]
#[test]
fn avif_files_decode() {
    for name in [
        "fox.profile0.8bpc.yuv420.avif",
        "Summer_in_Tomsk_720p_5x4_grid.avif",
    ] {
        let Some(bytes) = load(&format!("avif/{name}")) else {
            continue;
        };
        let image = heifer::decode(&bytes).unwrap();
        assert!(image.data.iter().any(|&s| s != image.data[0]), "{name}");
    }
}
