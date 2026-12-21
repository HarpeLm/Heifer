//! The RIFF container: layouts seen in practice, and malformed files.

use heifer_webp_dec::Error;
use heifer_webp_dec::container::{Animation, Bitstream, WebpFile};

fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    out.resize(out.len().next_multiple_of(2), 0);
    out
}

fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
    let body = chunks.concat();
    let mut out = b"RIFF".to_vec();
    out.extend((body.len() as u32 + 4).to_le_bytes());
    out.extend(b"WEBP");
    out.extend(body);
    out
}

/// Payload of a `VP8 ` chunk, up to the picture size.
fn lossy(width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0x10, 0, 0, 0x9D, 0x01, 0x2A];
    out.extend(width.to_le_bytes());
    out.extend(height.to_le_bytes());
    out
}

/// Payload of a `VP8L` chunk: the header, and an odd number of bytes in all.
fn lossless(width: u32, height: u32, alpha: bool) -> Vec<u8> {
    let bits = (width - 1) | (height - 1) << 14 | u32::from(alpha) << 28;
    let mut out = vec![0x2F];
    out.extend(bits.to_le_bytes());
    out
}

fn vp8x(flags: u8, width: u32, height: u32) -> Vec<u8> {
    let mut data = vec![flags, 0, 0, 0];
    data.extend(&(width - 1).to_le_bytes()[..3]);
    data.extend(&(height - 1).to_le_bytes()[..3]);
    chunk(b"VP8X", &data)
}

/// An `ANMF` chunk; `x` and `y` are stored halved.
fn anmf(x: u32, y: u32, width: u32, height: u32, flags: u8, chunks: &[Vec<u8>]) -> Vec<u8> {
    let mut data = Vec::new();
    for value in [x / 2, y / 2, width - 1, height - 1, 70] {
        data.extend(&value.to_le_bytes()[..3]);
    }
    data.push(flags);
    data.extend(chunks.concat());
    chunk(b"ANMF", &data)
}

fn anim() -> Vec<u8> {
    chunk(b"ANIM", &[1, 2, 3, 4, 5, 0])
}

#[test]
fn simple_files() {
    let bytes = riff(&[chunk(b"VP8 ", &lossy(33, 0x4000 | 17))]);
    let file = WebpFile::parse(&bytes).unwrap();
    assert_eq!((file.width, file.height, file.has_alpha), (33, 17, false));
    assert_eq!(file.frames.len(), 1);
    assert_eq!(
        file.frames[0].bitstream,
        Bitstream::Lossy(&lossy(33, 0x4000 | 17))
    );

    for alpha in [false, true] {
        let bytes = riff(&[chunk(b"VP8L", &lossless(16384, 1, alpha))]);
        let file = WebpFile::parse(&bytes).unwrap();
        assert_eq!((file.width, file.height, file.has_alpha), (16384, 1, alpha));
        assert_eq!(file.animation, None);
    }
}

#[test]
fn extended_still_image() {
    // Exif before the image, an unknown chunk, XMP after, and a second profile to ignore.
    let mut bytes = riff(&[
        vp8x(0x3C, 5, 6),
        chunk(b"EXIF", b"exif!"),
        chunk(b"ICCP", b"profile"),
        chunk(b"ICCP", b"other"),
        chunk(b"JUNK", b"???"),
        chunk(b"ALPH", &[1, 2, 3]),
        chunk(b"VP8 ", &lossy(5, 6)),
        chunk(b"XMP ", b"<x/>"),
    ]);
    bytes.extend(b"trailing data");
    let file = WebpFile::parse(&bytes).unwrap();
    assert_eq!((file.width, file.height, file.has_alpha), (5, 6, true));
    assert_eq!(file.icc, Some(&b"profile"[..]));
    assert_eq!(file.exif, Some(&b"exif!"[..]));
    assert_eq!(file.xmp, Some(&b"<x/>"[..]));
    assert_eq!(file.frames[0].alpha, Some(&[1, 2, 3][..]));

    // Without the flags, metadata does not count.
    let bytes = riff(&[
        vp8x(0, 5, 6),
        chunk(b"EXIF", b"exif"),
        chunk(b"VP8L", &lossless(5, 6, true)),
    ]);
    let file = WebpFile::parse(&bytes).unwrap();
    assert_eq!((file.exif, file.has_alpha), (None, true));
}

#[test]
fn animation() {
    let frames = [
        anmf(0, 0, 8, 8, 0, &[chunk(b"VP8L", &lossless(8, 8, true))]),
        anmf(
            2,
            4,
            6,
            4,
            3,
            &[
                chunk(b"ALPH", &[0]),
                chunk(b"VP8 ", &lossy(6, 4)),
                chunk(b"JUNK", b"x"),
            ],
        ),
    ];
    let bytes = riff(&[vp8x(0x02, 8, 8), anim(), frames.concat()]);
    let file = WebpFile::parse(&bytes).unwrap();
    assert_eq!(
        file.animation,
        Some(Animation {
            background: [3, 2, 1, 4],
            loop_count: 5
        })
    );
    assert!(file.has_alpha);
    let [first, second] = &file.frames[..] else {
        panic!("{} frames", file.frames.len());
    };
    assert_eq!((first.blend, first.dispose), (true, false));
    assert_eq!((second.x, second.y), (2, 4));
    assert_eq!((second.width, second.height), (6, 4));
    assert_eq!((second.blend, second.dispose), (false, true));
    assert_eq!((second.duration_ms, second.alpha), (70, Some(&[0][..])));

    let image = || vec![chunk(b"VP8L", &lossless(8, 8, false))];
    for (what, chunks) in [
        ("no ANIM", vec![anmf(0, 0, 8, 8, 0, &image())]),
        ("no frame", vec![anim()]),
        ("no image", vec![anim(), anmf(0, 0, 8, 8, 0, &[])]),
        ("outside", vec![anim(), anmf(2, 0, 8, 8, 0, &image())]),
        (
            "far outside",
            vec![anim(), anmf(0, 0x1FF_FFFE, 8, 8, 0, &image())],
        ),
        ("size mismatch", vec![anim(), anmf(0, 0, 8, 7, 0, &image())]),
        ("short ANMF", vec![anim(), chunk(b"ANMF", &[0; 15])]),
        ("short ANIM", vec![chunk(b"ANIM", &[0; 5])]),
    ] {
        let bytes = riff(&[vec![vp8x(0x02, 8, 8)], chunks].concat());
        assert!(
            matches!(WebpFile::parse(&bytes), Err(Error::Invalid(_))),
            "{what}"
        );
    }
}

#[test]
fn wrong_sizes() {
    let image = chunk(b"VP8L", &lossless(5, 6, false));
    // A missing pad byte, and a RIFF size that is too large, do no harm.
    let mut bytes = riff(std::slice::from_ref(&image));
    bytes.pop();
    assert!(WebpFile::parse(&bytes).is_ok());
    bytes[4..8].fill(0xFF);
    assert!(WebpFile::parse(&bytes).is_ok());
    // A chunk that ends after the file or after the RIFF chunk does.
    bytes[16] += 1;
    assert_eq!(WebpFile::parse(&bytes), Err(Error::UnexpectedEof));
    let mut bytes = riff(std::slice::from_ref(&image));
    bytes[4] -= 2;
    assert_eq!(WebpFile::parse(&bytes), Err(Error::UnexpectedEof));
    bytes[4] = 3;
    assert!(WebpFile::parse(&bytes).is_err());

    // Metadata cut short after the image does not.
    let mut bytes = riff(&[vp8x(0x08, 5, 6), image.clone(), chunk(b"EXIF", b"exif")]);
    bytes.truncate(bytes.len() - 2);
    let file = WebpFile::parse(&bytes).unwrap();
    assert_eq!((file.exif, file.frames.len()), (None, 1));

    for (what, chunks) in [
        ("canvas size", vec![vp8x(0, 6, 6), image.clone()]),
        (
            "canvas area",
            vec![vp8x(0, 1 << 24, 1 << 24), image.clone()],
        ),
        ("short VP8X", vec![chunk(b"VP8X", &[0; 9]), image]),
        ("empty image", vec![chunk(b"VP8 ", &lossy(0, 6))]),
        ("no image", vec![chunk(b"JUNK", b"")]),
    ] {
        let bytes = riff(&chunks);
        let result = WebpFile::parse(&bytes);
        assert!(matches!(result, Err(Error::Invalid(_))), "{what}");
    }
}

/// Truncated or corrupted at any byte, a file gives an error or a consistent result, no panic.
#[test]
fn damaged_files() {
    let bytes = riff(&[
        vp8x(0x3E, 8, 8),
        chunk(b"ICCP", b"profile"),
        anim(),
        anmf(0, 0, 8, 8, 0, &[chunk(b"VP8L", &lossless(8, 8, true))]),
        anmf(2, 2, 6, 6, 0, &[chunk(b"VP8 ", &lossy(6, 6))]),
        chunk(b"EXIF", b"exif"),
    ]);
    WebpFile::parse(&bytes).unwrap();
    for end in 0..bytes.len() {
        let _ = WebpFile::parse(&bytes[..end]);
    }
    for at in 0..bytes.len() {
        for value in [0, 1, 0x7F, 0x80, 0xFE, 0xFF] {
            let mut bytes = bytes.clone();
            bytes[at] = value;
            if let Ok(file) = WebpFile::parse(&bytes) {
                for frame in file.frames {
                    assert!(frame.x + frame.width <= file.width);
                    assert!(frame.y + frame.height <= file.height);
                }
            }
        }
    }
}
