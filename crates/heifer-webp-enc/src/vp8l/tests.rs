//! Every transform and size that the format has, whether or not a preset would choose it, decoded
//! by libwebp's `dwebp`. Skipped when it is not installed; `HEIFER_DWEBP` names another binary.

use super::*;
use std::io::Write;
use std::process::{Command, Stdio};

const WIDTH: usize = 150;
const HEIGHT: usize = 90;

/// The RGBA bytes that `dwebp` reads from a payload, or none without `dwebp`.
fn dwebp(payload: &[u8]) -> Option<Vec<u8>> {
    let tool = std::env::var_os("HEIFER_DWEBP").unwrap_or_else(|| "dwebp".into());
    let mut run = Command::new(tool)
        .args(["-quiet", "-pam", "-o", "-", "--", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let file = crate::riff::file(&[(*b"VP8L", payload)]).unwrap();
    run.stdin.take().unwrap().write_all(&file).unwrap();
    let pam = run.wait_with_output().unwrap().stdout;
    let header = pam.windows(7).position(|w| w == b"ENDHDR\n");
    Some(pam[header.expect("dwebp refuses the file") + 7..].to_vec())
}

fn check(name: &str, px: &[u32], family: Family, settings: &Settings) {
    let colours = transform::palette(px);
    let mut w = BitWriter::default();
    w.put(0x2f, 8);
    w.put(WIDTH as u32 - 1, 14);
    w.put(HEIGHT as u32 - 1, 14);
    w.put(1, 4);
    let colours = colours.as_deref();
    w.append(&encode_with(px.into(), WIDTH, colours, family, settings, 2));
    if let Some(decoded) = dwebp(&w.finish()) {
        let rgba = px.iter().flat_map(|p| {
            let [b, g, r, a] = p.to_le_bytes();
            [r, g, b, a]
        });
        assert!(decoded.into_iter().eq(rgba), "{name}: pixels differ");
    }
}

/// Related channels with noise, or few colours that come back.
fn picture(colours: Option<u32>) -> Vec<u32> {
    let mut seed = 5u32;
    (0..WIDTH * HEIGHT)
        .map(|i| {
            let (x, y) = ((i % WIDTH) as u32, (i / WIDTH) as u32);
            seed = seed.wrapping_mul(0x915f_77f5).wrapping_add(1);
            let noise = seed >> 30;
            match colours {
                Some(n) => ((x / 5 * y + noise) % n).wrapping_mul(0x9e37_79b1),
                None => {
                    let green = (x + y) / 2 + noise;
                    let [red, blue] = [green * 3 / 2, 250 - green].map(|v| v & 0xff);
                    (255 - y) << 24 | red << 16 | green << 8 | blue
                }
            }
        })
        .collect()
}

const RAW: Family = Family {
    palette: false,
    subtract_green: false,
    predictor: false,
};
const PREDICTED: Family = Family {
    predictor: true,
    ..RAW
};

fn settings(family: Family) -> [Settings; 4] {
    let pixels = WIDTH * HEIGHT;
    [
        Settings::fast(family, pixels),
        Settings::medium(family, pixels),
        Settings::thorough(family, pixels),
        Settings::slow(family, 3),
    ]
}

#[test]
fn every_transform_decodes() {
    for subtract_green in [false, true] {
        for predictor in [false, true] {
            let family = Family {
                palette: false,
                subtract_green,
                predictor,
            };
            for s in settings(family) {
                check("transforms", &picture(None), family, &s);
            }
        }
    }
    let palette = Family {
        palette: true,
        ..RAW
    };
    for colours in [1, 2, 3, 4, 5, 16, 17, 256] {
        for s in settings(palette) {
            check("palette", &picture(Some(colours)), palette, &s);
        }
    }
    // The picture does need the cross-colour transform.
    let chosen = choose_transforms(picture(None).into(), WIDTH, &settings(PREDICTED)[1], 1);
    let cross = chosen.cross.unwrap();
    assert!(cross.tiles.iter().any(|&t| t != Cross::default()));
}

#[test]
fn every_mode_and_tile_size_decodes() {
    const EACH: [[u8; 1]; transform::MODES] = {
        let mut each = [[0]; transform::MODES];
        let mut i = 0;
        while i < each.len() {
            each[i] = [i as u8];
            i += 1;
        }
        each
    };
    let medium = settings(PREDICTED)[1];
    for modes in &EACH {
        check(
            "mode",
            &picture(None),
            PREDICTED,
            &Settings { modes, ..medium },
        );
    }
    for bits in 2..=9 {
        let mut settings = Settings {
            predictor_bits: bits,
            cross_bits: Some(bits),
            ..medium
        };
        if let Some((sizes, _)) = &mut settings.coding.groups {
            *sizes = (bits, bits);
        }
        check("tiles", &picture(None), PREDICTED, &settings);
    }
}

#[test]
fn every_cache_size_decodes() {
    for px in [picture(Some(900)), picture(None)] {
        for bits in 0..=11 {
            for mut settings in settings(RAW) {
                settings.coding.cache_bits = (bits, bits);
                let parsed = image::parse(&px, WIDTH, &settings.coding, 1);
                assert_eq!(parsed.groups.layout.cache_bits, bits);
                check("cache", &px, RAW, &settings);
            }
        }
    }
}

#[test]
fn threads_do_not_change_the_bytes() {
    for px in [picture(None), picture(Some(900)), picture(Some(30))] {
        for speed in [
            SpeedPreset::Fast,
            SpeedPreset::Medium,
            SpeedPreset::Thorough,
            SpeedPreset::Slow,
        ] {
            let encode = |workers| {
                let mut w = BitWriter::default();
                encode_stream(&mut w, px.clone(), WIDTH, speed, true, workers);
                w.finish()
            };
            let one = encode(1);
            assert!(encode(3) == one && encode(16) == one, "{speed:?}");
        }
    }
}
