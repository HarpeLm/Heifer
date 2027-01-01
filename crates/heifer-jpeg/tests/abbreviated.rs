//! Strips of TIFF files.

use heifer_jpeg::Error;
use heifer_jpeg::abbreviated::{Encoder, Scratch, Tables, decode};

#[test]
fn a_strip_that_repeats_a_component() {
    let encoder = Encoder::new(1, 75);
    let tables = Tables::parse(&encoder.tables()).unwrap();
    let mut gray = Vec::new();
    encoder.encode(&[200; 64], 8, &mut Scratch::default(), &mut gray);
    let sos = gray.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
    let scan = &gray[sos..gray.len() - 2];
    let mut file = vec![0xFF, 0xD8, 0xFF, 0xC0, 0, 17, 8, 0, 8, 0, 8, 3];
    file.extend([1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
    for _ in 0..3 {
        file.extend(scan);
    }
    file.extend([0xFF, 0xD9]);
    let mut out = [7; 192];
    let got = decode(&file, &tables, 8, 3, false, &mut out);
    assert!(matches!(got, Err(Error::Corrupt("missing component"))));
}
