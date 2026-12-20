//! The Display P3 ICC profile that `--color-space display-p3` output carries.
//!
//! The library has no public Display P3 profile, so the CLI builds a small matrix/TRC RGB
//! profile (ICC.1:2010): D50 colorants for the Display P3 primaries, the sRGB transfer curve as
//! a `para` curve (function type 3, IEC 61966-2.1), and the D50 media white point. Without it a
//! viewer assumes sRGB for the Display P3 pixel values and shows them too dull.

/// The D50 PCS white point, as XYZ with Y = 1 (ICC.1 section 6.3.4.2).
const D50: [f64; 3] = [0.9642, 1.0, 0.8249];

/// The Display P3 colorants adapted to D50, as `rXYZ`, `gXYZ` and `bXYZ`.
const COLORANTS: [[f64; 3]; 3] = [
    [0.515_121, 0.241_190, -0.001_054],
    [0.291_993, 0.692_245, 0.041_888],
    [0.157_199, 0.066_566, 0.784_128],
];

/// The sRGB transfer function as `para` parameters g, a, b, c, d (function type 3).
const SRGB_CURVE: [f64; 5] = [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045];

/// Returns an ICC v2.1 profile for Display P3 (a few hundred bytes).
pub(crate) fn display_p3_profile() -> Vec<u8> {
    let mut desc = b"desc".to_vec();
    desc.extend([0u8; 4]);
    let name = b"Display P3\0";
    desc.extend((name.len() as u32).to_be_bytes());
    desc.extend(name);
    desc.extend([0u8; 8 + 3 + 67]); // Unicode and ScriptCode parts: all empty

    let mut cprt = b"text".to_vec();
    cprt.extend([0u8; 4]);
    cprt.extend(b"No copyright, use freely\0");

    let xyz = |v: [f64; 3]| {
        let mut t = b"XYZ ".to_vec();
        t.extend([0u8; 4]);
        for c in v {
            t.extend(s15f16(c));
        }
        t
    };

    let mut curve = b"para".to_vec();
    curve.extend([0u8; 4]);
    curve.extend(3u16.to_be_bytes());
    curve.extend([0u8; 2]);
    for p in SRGB_CURVE {
        curve.extend(s15f16(p));
    }

    let tags: [([u8; 4], Vec<u8>); 9] = [
        (*b"desc", desc),
        (*b"cprt", cprt),
        (*b"wtpt", xyz(D50)),
        (*b"rXYZ", xyz(COLORANTS[0])),
        (*b"gXYZ", xyz(COLORANTS[1])),
        (*b"bXYZ", xyz(COLORANTS[2])),
        (*b"rTRC", curve.clone()),
        (*b"gTRC", curve.clone()),
        (*b"bTRC", curve),
    ];

    // Tag table: a count, then (signature, offset, size) per tag. Data is 4-byte aligned.
    let mut table = (tags.len() as u32).to_be_bytes().to_vec();
    let mut body = Vec::new();
    let mut offset = 128 + 4 + 12 * tags.len();
    for (sig, data) in &tags {
        table.extend(sig);
        table.extend((offset as u32).to_be_bytes());
        table.extend((data.len() as u32).to_be_bytes());
        let padded = data.len().next_multiple_of(4);
        body.extend(data);
        body.resize(body.len() + padded - data.len(), 0);
        offset += padded;
    }

    let total = 128 + table.len() + body.len();
    let mut profile = Vec::with_capacity(total);
    profile.extend((total as u32).to_be_bytes()); // profile size
    profile.extend([0u8; 4]); // preferred CMM
    profile.extend([0x02, 0x10, 0, 0]); // version 2.1
    profile.extend(b"mntr"); // display device class
    profile.extend(b"RGB "); // colour space
    profile.extend(b"XYZ "); // profile connection space
    profile.extend([0u8; 12]); // creation date
    profile.extend(b"acsp");
    profile.extend([0u8; 28]); // platform, flags, manufacturer, model, attributes, intent
    for c in D50 {
        profile.extend(s15f16(c)); // PCS illuminant
    }
    profile.extend([0u8; 48]); // creator, profile ID, reserved
    profile.extend(table);
    profile.extend(body);
    profile
}

/// An ICC `s15Fixed16Number`, big-endian.
fn s15f16(v: f64) -> [u8; 4] {
    ((v * 65536.0).round() as i32).to_be_bytes()
}
