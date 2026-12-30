//! Decoded picture hash SEI message (H.265 §D.2.19 / §D.3.19): an MD5, CRC or checksum of each
//! decoded picture, written by the encoder so that decoders can check bit-exactness.

use crate::Error;
use crate::bitreader::BitReader;
use crate::recon::{Frame, Frame8};

/// A decoded picture hash, one value per colour component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PictureHash {
    /// MD5 of each component.
    Md5(Vec<[u8; 16]>),
    /// CRC-16 (polynomial 0x1021) of each component.
    Crc(Vec<u16>),
    /// 32-bit checksum of each component.
    Checksum(Vec<u32>),
}

impl PictureHash {
    /// Name of the hash type.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Md5(_) => "MD5",
            Self::Crc(_) => "CRC",
            Self::Checksum(_) => "checksum",
        }
    }

    /// Computes the same kind of hash over `frame` (uncropped decoded picture).
    pub fn compute_like(&self, frame: &Frame) -> Self {
        let planes = (0..self.len()).map(|c| plane(frame, c));
        match self {
            Self::Md5(_) => Self::Md5(
                planes
                    .map(|(s, w, h, bd)| md5(&plane_bytes(s, w, h, bd)))
                    .collect(),
            ),
            Self::Crc(_) => Self::Crc(planes.map(|(s, w, h, bd)| crc16(s, w, h, bd)).collect()),
            Self::Checksum(_) => {
                Self::Checksum(planes.map(|(s, w, h, bd)| checksum(s, w, h, bd)).collect())
            }
        }
    }

    /// Computes the same kind of hash over an 8-bit `Frame8` (uncropped decoded picture).
    pub(crate) fn compute_like_8(&self, frame: &Frame8) -> Self {
        let planes = (0..self.len()).map(|c| {
            let (w, h) = (frame.widths[c] as usize, frame.heights[c] as usize);
            (&frame.planes[c][..w * h], w, h)
        });
        match self {
            Self::Md5(_) => Self::Md5(planes.map(|(s, _, _)| md5(s)).collect()),
            Self::Crc(_) => Self::Crc(planes.map(|(s, w, h)| crc16(s, w, h, 8)).collect()),
            Self::Checksum(_) => {
                Self::Checksum(planes.map(|(s, w, h)| checksum(s, w, h, 8)).collect())
            }
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Md5(v) => v.len(),
            Self::Crc(v) => v.len(),
            Self::Checksum(v) => v.len(),
        }
    }
}

fn plane(frame: &Frame, c: usize) -> (&[u16], usize, usize, u8) {
    (
        &frame.planes[c],
        frame.widths[c] as usize,
        frame.heights[c] as usize,
        frame.bit_depth[usize::from(c > 0)],
    )
}

/// Samples as bytes: one per sample up to 8 bits, two (little-endian) above.
fn plane_bytes(samples: &[u16], w: usize, h: usize, bit_depth: u8) -> Vec<u8> {
    let s = &samples[..w * h];
    if bit_depth > 8 {
        s.iter().flat_map(|v| v.to_le_bytes()).collect()
    } else {
        s.iter().map(|&v| v as u8).collect()
    }
}

fn crc16<T: Copy + Into<u32>>(samples: &[T], w: usize, h: usize, bit_depth: u8) -> u16 {
    let mut crc: u32 = 0xFFFF;
    let mut push_bit = |bit: u32| {
        let msb = (crc >> 15) & 1;
        crc = (((crc << 1) + bit) & 0xFFFF) ^ (msb * 0x1021);
    };
    for &v in &samples[..w * h] {
        let v: u32 = v.into();
        for i in 0..8 {
            push_bit((v >> (7 - i)) & 1);
        }
        if bit_depth > 8 {
            for i in 0..8 {
                push_bit((v >> (15 - i)) & 1);
            }
        }
    }
    for _ in 0..16 {
        push_bit(0);
    }
    crc as u16
}

fn checksum<T: Copy + Into<u32>>(samples: &[T], w: usize, h: usize, bit_depth: u8) -> u32 {
    let mut sum: u32 = 0;
    for y in 0..h {
        for x in 0..w {
            let mask = ((x & 0xFF) ^ (y & 0xFF) ^ (x >> 8) ^ (y >> 8)) as u32;
            let v: u32 = samples[y * w + x].into();
            sum = sum.wrapping_add((v & 0xFF) ^ mask);
            if bit_depth > 8 {
                sum = sum.wrapping_add((v >> 8) ^ mask);
            }
        }
    }
    sum
}

/// Source scan type from a `pic_timing` SEI message (H.265 §D.3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceScanType {
    /// `0`: interlaced source.
    Interlaced,
    /// `1`: progressive source.
    Progressive,
    /// `2`: unspecified.
    Unspecified,
    /// `3`: reserved.
    Reserved,
}

/// Picture display structure from a `pic_timing` SEI message (H.265 Table D.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PicStruct {
    /// `0`: frame.
    Frame,
    /// `1`: top field.
    TopField,
    /// `2`: bottom field.
    BottomField,
    /// `3`: top field, bottom field, in that order.
    TopBottom,
    /// `4`: bottom field, top field, in that order.
    BottomTop,
    /// `5`: top field, bottom field, top field repeated.
    TopBottomTop,
    /// `6`: bottom field, top field, bottom field repeated.
    BottomTopBottom,
    /// `7`: frame doubling.
    FrameDoubling,
    /// `8`: frame tripling.
    FrameTripling,
    /// `9`: top field paired with previous bottom field in output order.
    TopPairedPrevBottom,
    /// `10`: bottom field paired with previous top field in output order.
    BottomPairedPrevTop,
    /// `11`: top field paired with next bottom field in output order.
    TopPairedNextBottom,
    /// `12`: bottom field paired with next top field in output order.
    BottomPairedNextTop,
    /// `13..=15`: reserved.
    Reserved(u8),
}

impl PicStruct {
    /// Maps a 4-bit `pic_struct` value from Table D.2.
    pub fn from_raw(v: u8) -> Self {
        match v {
            0 => Self::Frame,
            1 => Self::TopField,
            2 => Self::BottomField,
            3 => Self::TopBottom,
            4 => Self::BottomTop,
            5 => Self::TopBottomTop,
            6 => Self::BottomTopBottom,
            7 => Self::FrameDoubling,
            8 => Self::FrameTripling,
            9 => Self::TopPairedPrevBottom,
            10 => Self::BottomPairedPrevTop,
            11 => Self::TopPairedNextBottom,
            12 => Self::BottomPairedNextTop,
            other => Self::Reserved(other),
        }
    }

    /// Whether this picture represents a single field.
    pub fn is_field(self) -> bool {
        matches!(
            self,
            Self::TopField
                | Self::BottomField
                | Self::TopPairedPrevBottom
                | Self::BottomPairedPrevTop
                | Self::TopPairedNextBottom
                | Self::BottomPairedNextTop
        )
    }
}

/// Frame/field information from a `pic_timing` SEI message (H.265 §D.2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PicTiming {
    /// Display structure (`pic_struct`).
    pub pic_struct: PicStruct,
    /// Source scan type (`source_scan_type`).
    pub source_scan_type: SourceScanType,
    /// `duplicate_flag`.
    pub duplicate_flag: bool,
}

/// Calls `on_msg(payload_type, payload)` for each SEI message in `rbsp` until one returns
/// `Some(value)` or the RBSP trailing bits are reached.
fn find_sei<T>(
    rbsp: &[u8],
    mut on_msg: impl FnMut(usize, &[u8]) -> Result<Option<T>, Error>,
) -> Result<Option<T>, Error> {
    let mut i = 0;
    let read_var = |i: &mut usize| -> Result<usize, Error> {
        let mut v = 0;
        loop {
            let b = *rbsp.get(*i).ok_or(Error::UnexpectedEof)?;
            *i += 1;
            v = usize::checked_add(v, usize::from(b)).ok_or(Error::UnexpectedEof)?;
            if b != 0xFF {
                return Ok(v);
            }
        }
    };
    while i < rbsp.len() && rbsp[i] != 0x80 {
        let payload_type = read_var(&mut i)?;
        let size = read_var(&mut i)?;
        let payload = i
            .checked_add(size)
            .and_then(|end| rbsp.get(i..end))
            .ok_or(Error::UnexpectedEof)?;
        i += size;
        if let Some(found) = on_msg(payload_type, payload)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Parses a `pic_timing` SEI message (payload type 1, §D.2.3) when
/// `frame_field_info_present_flag` is set in the active SPS VUI.
pub fn parse_pic_timing(
    rbsp: &[u8],
    frame_field_info_present: bool,
) -> Result<Option<PicTiming>, Error> {
    if !frame_field_info_present {
        return Ok(None);
    }
    find_sei(rbsp, |payload_type, payload| {
        if payload_type != 1 {
            return Ok(None);
        }
        let &b = payload.first().ok_or(Error::UnexpectedEof)?;
        let pic_struct = PicStruct::from_raw(b >> 4);
        let source_scan_type = match (b >> 2) & 0x03 {
            0 => SourceScanType::Interlaced,
            1 => SourceScanType::Progressive,
            2 => SourceScanType::Unspecified,
            _ => SourceScanType::Reserved,
        };
        let duplicate_flag = (b & 0x02) != 0;
        Ok(Some(PicTiming {
            pic_struct,
            source_scan_type,
            duplicate_flag,
        }))
    })
}

/// How the samples of an alpha layer are read, from an alpha channel information SEI message
/// (§F.14.2.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AlphaChannelInfo {
    /// `alpha_channel_use_idc` is 1: the colours are already multiplied by alpha.
    pub premultiplied: bool,
    /// Bit depth of the two values below.
    pub bit_depth: u8,
    /// `alpha_transparent_value`: the sample of a transparent pixel.
    pub transparent: u16,
    /// `alpha_opaque_value`: the sample of an opaque pixel.
    pub opaque: u16,
    /// `alpha_channel_incr_flag`: samples above the lower of these two values count one more.
    pub increment: bool,
}

/// The alpha channel information of an SEI RBSP (payload type 165), if any.
pub(crate) fn parse_alpha_channel_info(rbsp: &[u8]) -> Result<Option<AlphaChannelInfo>, Error> {
    find_sei(rbsp, |payload_type, payload| {
        let mut r = BitReader::new(payload);
        // alpha_channel_cancel_flag
        if payload_type != 165 || r.flag()? {
            return Ok(None);
        }
        let premultiplied = r.bits(3)? == 1;
        let bit_depth = r.bits(3)? as u8 + 8;
        let mut value = || r.bits(u32::from(bit_depth) + 1).map(|v| v as u16);
        Ok(Some(AlphaChannelInfo {
            premultiplied,
            bit_depth,
            transparent: value()?,
            opaque: value()?,
            increment: r.flag()?,
        }))
    })
}

/// `ViewId` of the left and right views, for the first display of a three-dimensional reference
/// displays information SEI message (payload type 176, §G.14.2.3), if any.
pub(crate) fn parse_stereo_views(rbsp: &[u8]) -> Result<Option<(u16, u16)>, Error> {
    find_sei(rbsp, |payload_type, payload| {
        if payload_type != 176 {
            return Ok(None);
        }
        let mut r = BitReader::new(payload);
        r.ue_max(31, "prec_ref_display_width")?;
        // ref_viewing_distance_flag
        if r.flag()? {
            r.ue_max(31, "prec_ref_viewing_dist")?;
        }
        r.ue_max(31, "num_ref_displays_minus1")?;
        let mut view = || {
            r.ue_max(1023, "left_view_id or right_view_id")
                .map(|v| v as u16)
        };
        Ok(Some((view()?, view()?)))
    })
}

/// Parses an SEI RBSP and returns the decoded picture hash it contains, if any.
pub fn parse_picture_hash(
    rbsp: &[u8],
    num_components: usize,
) -> Result<Option<PictureHash>, Error> {
    find_sei(rbsp, |payload_type, payload| {
        if payload_type != 132 {
            return Ok(None);
        }
        let (&hash_type, rest) = payload.split_first().ok_or(Error::UnexpectedEof)?;
        let need = |n: usize| -> Result<(), Error> {
            if rest.len() < n * num_components {
                Err(Error::UnexpectedEof)
            } else {
                Ok(())
            }
        };
        Ok(Some(match hash_type {
            0 => {
                need(16)?;
                PictureHash::Md5(
                    rest.chunks_exact(16)
                        .take(num_components)
                        .map(|c| c.try_into().expect("16 bytes"))
                        .collect(),
                )
            }
            1 => {
                need(2)?;
                PictureHash::Crc(
                    rest.chunks_exact(2)
                        .take(num_components)
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect(),
                )
            }
            2 => {
                need(4)?;
                PictureHash::Checksum(
                    rest.chunks_exact(4)
                        .take(num_components)
                        .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]]))
                        .collect(),
                )
            }
            _ => return Err(Error::Invalid("unknown decoded picture hash type")),
        }))
    })
}

/// MD5 (RFC 1321).
pub fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: [u32; 64] =
        core::array::from_fn(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32);
    let mut state: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    for chunk in msg.chunks_exact(64) {
        let m: [u32; 16] = core::array::from_fn(|i| {
            u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().expect("4 bytes"))
        });
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        state = [
            state[0].wrapping_add(a),
            state[1].wrapping_add(b),
            state[2].wrapping_add(c),
            state[3].wrapping_add(d),
        ];
    }
    let mut out = [0u8; 16];
    for (i, s) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huge_sei_payload_size_is_eof() {
        // 0xFF bytes then a size: the payload runs past the end, an error and no panic.
        let mut rbsp = vec![0x01, 0xFF, 0xFF, 0x10];
        rbsp.push(0x80);
        assert_eq!(parse_picture_hash(&rbsp, 3), Err(Error::UnexpectedEof));
    }

    fn hex(d: [u8; 16]) -> String {
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn md5_reference_vectors() {
        assert_eq!(hex(md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            hex(md5(
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"
            )),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
    }

    /// The hashes of 8-bit planes are those of the same samples stored in 16 bits.
    #[test]
    fn hashes_of_both_kinds_of_frames_agree() {
        let sizes = ([300, 150, 150], [259, 130, 130]);
        let samples = |n: u32, c: u32| (0..n).map(move |i| (i * 31 + i / 7 * 5 + c) as u8);
        let planes = [0, 1, 2].map(|c| samples(sizes.0[c] * sizes.1[c], c as u32).collect());
        let deep = Frame {
            planes: planes
                .each_ref()
                .map(|p: &Vec<u8>| p.iter().map(|&v| v.into()).collect()),
            widths: sizes.0,
            heights: sizes.1,
            bit_depth: [8, 8],
            chroma_format: 1,
            ..Frame::default()
        };
        let frame = Frame8 {
            planes,
            widths: sizes.0,
            heights: sizes.1,
            bit_depth: [8, 8],
            chroma_format: 1,
            ..Frame8::default()
        };
        for kind in [
            PictureHash::Md5(vec![[0; 16]; 3]),
            PictureHash::Crc(vec![0; 3]),
            PictureHash::Checksum(vec![0; 3]),
        ] {
            let hash = kind.compute_like_8(&frame);
            assert_ne!(hash, kind);
            assert_eq!(hash, kind.compute_like(&deep));
        }
    }

    #[test]
    fn parses_md5_hash_message() {
        let mut rbsp = vec![132, 1 + 3 * 16, 0];
        rbsp.extend((0..48).map(|i| i as u8));
        rbsp.push(0x80);
        let hash = parse_picture_hash(&rbsp, 3).unwrap().unwrap();
        let PictureHash::Md5(v) = hash else { panic!() };
        assert_eq!(v.len(), 3);
        assert_eq!(v[1][0], 16);
    }

    #[test]
    fn skips_other_messages() {
        let rbsp = [5, 2, 0xAA, 0xBB, 0x80];
        assert_eq!(parse_picture_hash(&rbsp, 3).unwrap(), None);
    }

    #[test]
    fn parses_pic_timing_fields_and_frame_doubling() {
        // payload_type 1, size 1, byte = (pic_struct << 4) | (source_scan_type << 2) | (dup << 1)
        let top_field = [1, 1, 1 << 4, 0x80];
        let pt = parse_pic_timing(&top_field, true).unwrap().unwrap();
        assert_eq!(pt.pic_struct, PicStruct::TopField);
        assert!(pt.pic_struct.is_field());
        assert_eq!(pt.source_scan_type, SourceScanType::Interlaced);
        assert!(!pt.duplicate_flag);

        let bottom_paired = [1, 1, (10 << 4) | 0b10, 0x80];
        let pt = parse_pic_timing(&bottom_paired, true).unwrap().unwrap();
        assert_eq!(pt.pic_struct, PicStruct::BottomPairedPrevTop);
        assert!(pt.pic_struct.is_field());
        assert!(pt.duplicate_flag);

        let doubling = [1, 1, (7 << 4) | (1 << 2), 0x80];
        let pt = parse_pic_timing(&doubling, true).unwrap().unwrap();
        assert_eq!(pt.pic_struct, PicStruct::FrameDoubling);
        assert!(!pt.pic_struct.is_field());
        assert_eq!(pt.source_scan_type, SourceScanType::Progressive);

        // Ignored when frame_field_info_present_flag is false.
        assert_eq!(parse_pic_timing(&top_field, false).unwrap(), None);

        // Empty payload is UnexpectedEof.
        assert_eq!(
            parse_pic_timing(&[1, 0, 0x80], true),
            Err(Error::UnexpectedEof)
        );
    }

    /// The CRC of §D.3.19 is CRC-CCITT started at 0x1D0F, and its samples go low byte first.
    #[test]
    fn hashes_match_reference_values() {
        for (bits, crc, checksum) in [
            (
                8,
                [0x55ED, 0xEADB, 0x258D],
                [0x97_603A, 0x25_E565, 0x25_ED0D],
            ),
            (
                10,
                [0x41B1, 0x381F, 0xAA65],
                [0x12E_54B7, 0x3E_C134, 0x3E_C8DC],
            ),
        ] {
            let sizes = [(300, 259), (150, 130), (150, 130)];
            let samples = |c: usize| {
                let (w, h) = sizes[c];
                (0..w * h).map(move |i| (i * 31 + i / 7 * 5 + c as u32) as u16 & ((1 << bits) - 1))
            };
            let frame = Frame {
                planes: [0, 1, 2].map(|c| samples(c).collect()),
                widths: sizes.map(|s| s.0),
                heights: sizes.map(|s| s.1),
                // Only one depth is over 8 bits: each plane goes by its own.
                bit_depth: [bits, bits],
                chroma_format: 1,
                ..Frame::default()
            };
            let hash = PictureHash::Crc(vec![0; 3]).compute_like(&frame);
            assert_eq!(hash, PictureHash::Crc(crc.to_vec()));
            let hash = PictureHash::Checksum(vec![0; 3]).compute_like(&frame);
            assert_eq!(hash, PictureHash::Checksum(checksum.to_vec()));
            // MD5 reads two bytes per sample above 8 bits, the low one first.
            let bytes = |c| -> Vec<u8> {
                let bytes = samples(c).flat_map(u16::to_le_bytes);
                bytes.step_by(if bits > 8 { 1 } else { 2 }).collect()
            };
            let hash = PictureHash::Md5(vec![[0; 16]; 3]).compute_like(&frame);
            let md5s = [0, 1, 2].map(|c| md5(&bytes(c)));
            assert_eq!(hash, PictureHash::Md5(md5s.to_vec()));
            let mixed = Frame {
                bit_depth: [8, bits],
                ..frame
            };
            let PictureHash::Crc(mixed) = PictureHash::Crc(vec![0; 3]).compute_like(&mixed) else {
                panic!()
            };
            assert_eq!(mixed[1..], crc[1..]);
            assert_eq!(mixed[0] == crc[0], bits == 8);
        }
    }

    #[test]
    fn parses_crc_and_checksum_messages() {
        // After another message, as encoders send them.
        let message = |kind: u8, size: usize| {
            let mut rbsp = vec![5, 1, 0xAA, 132, 1 + size as u8, kind];
            rbsp.extend(1..=size as u8);
            rbsp.push(0x80);
            rbsp
        };
        let crc = PictureHash::Crc(vec![0x0102, 0x0304, 0x0506]);
        let sum = PictureHash::Checksum(vec![0x0102_0304, 0x0506_0708, 0x090A_0B0C]);
        assert_eq!(parse_picture_hash(&message(1, 6), 3), Ok(Some(crc)));
        assert_eq!(parse_picture_hash(&message(2, 12), 3), Ok(Some(sum)));
        // One byte too few for the three components.
        for (kind, size) in [(0, 47), (1, 5), (2, 11)] {
            let short = parse_picture_hash(&message(kind, size), 3);
            assert_eq!(short, Err(Error::UnexpectedEof));
        }
        assert!(parse_picture_hash(&message(3, 48), 3).is_err());
    }

    #[test]
    fn a_message_may_end_the_data() {
        assert_eq!(parse_picture_hash(&[5, 1, 0xAA], 3), Ok(None));
        let unspecified = [1, 1, 2 << 2, 0x80];
        let timing = parse_pic_timing(&unspecified, true).unwrap().unwrap();
        assert_eq!(timing.source_scan_type, SourceScanType::Unspecified);
    }

    #[test]
    fn reads_the_messages_of_apple_videos() {
        let straight = [0xa5, 4, 0, 0, 0x7f, 0x90, 0x80];
        let info = parse_alpha_channel_info(&straight).unwrap().unwrap();
        assert_eq!(
            info,
            AlphaChannelInfo {
                premultiplied: false,
                bit_depth: 8,
                transparent: 0,
                opaque: 255,
                increment: false,
            }
        );
        let premultiplied = [0xa5, 4, 0x10, 0, 0x7f, 0x90, 0x80];
        let info = parse_alpha_channel_info(&premultiplied).unwrap().unwrap();
        assert!(info.premultiplied);
        // Cancelled, and cut.
        assert_eq!(parse_alpha_channel_info(&[0xa5, 1, 0x80, 0x80]), Ok(None));
        assert!(parse_alpha_channel_info(&[0xa5, 2, 0, 0, 0x80]).is_err());

        let displays = [0xb0, 4, 4, 0x0d, 0, 0x20, 0x80];
        assert_eq!(parse_stereo_views(&displays), Ok(Some((0, 1))));
        assert_eq!(parse_stereo_views(&straight), Ok(None));
    }
}
