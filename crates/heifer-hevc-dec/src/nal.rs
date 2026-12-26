//! NAL units (H.265 §7.3.1): splitting an Annex B stream, removing emulation prevention
//! bytes, and parsing the 2-byte NAL unit header.

use std::borrow::Cow;

use crate::Error;

/// NAL unit types used by HEIF still images (H.265 Table 7-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NalUnitType {
    /// Coded slice of a random access point picture (`BLA_W_LP`..`CRA_NUT`, 16..=21).
    IrapSlice(u8),
    /// Coded slice of any other picture (0..=9).
    OtherSlice(u8),
    /// Video parameter set (32).
    Vps,
    /// Sequence parameter set (33).
    Sps,
    /// Picture parameter set (34).
    Pps,
    /// Access unit delimiter (35).
    AccessUnitDelimiter,
    /// Prefix supplemental enhancement information (39).
    PrefixSei,
    /// Suffix supplemental enhancement information (40).
    SuffixSei,
    /// Any other type (reserved, unspecified, end of sequence...).
    Other(u8),
}

impl NalUnitType {
    /// Converts the 6-bit `nal_unit_type` field.
    pub fn from_raw(t: u8) -> Self {
        match t {
            0..=9 => Self::OtherSlice(t),
            16..=21 => Self::IrapSlice(t),
            32 => Self::Vps,
            33 => Self::Sps,
            34 => Self::Pps,
            35 => Self::AccessUnitDelimiter,
            39 => Self::PrefixSei,
            40 => Self::SuffixSei,
            _ => Self::Other(t),
        }
    }

    /// Whether this NAL unit contains a coded slice.
    pub fn is_slice(self) -> bool {
        matches!(self, Self::IrapSlice(_) | Self::OtherSlice(_))
    }
}

/// The 2-byte NAL unit header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalHeader {
    /// Kind of payload.
    pub unit_type: NalUnitType,
    /// Layer (0 for single-layer streams).
    pub layer_id: u8,
    /// Temporal sub-layer (0 for still images).
    pub temporal_id: u8,
}

impl NalHeader {
    /// Parses the first two bytes of a NAL unit.
    pub fn parse(nal: &[u8]) -> Result<Self, Error> {
        let [b0, b1, ..] = *nal else {
            return Err(Error::UnexpectedEof);
        };
        if b0 & 0x80 != 0 {
            return Err(Error::Invalid("forbidden_zero_bit is set"));
        }
        let temporal_id_plus1 = b1 & 0x07;
        if temporal_id_plus1 == 0 {
            return Err(Error::Invalid("nuh_temporal_id_plus1 is 0"));
        }
        Ok(Self {
            unit_type: NalUnitType::from_raw((b0 >> 1) & 0x3F),
            layer_id: ((b0 & 1) << 5) | (b1 >> 3),
            temporal_id: temporal_id_plus1 - 1,
        })
    }
}

/// Whether the decoders read this NAL unit: reserved and unspecified types are ignored
/// (§7.4.2.2), even with a header that is not valid.
pub(crate) fn is_read(nal: &[u8]) -> bool {
    nal.first().is_none_or(|b| (b >> 1) & 0x3F <= 40)
}

/// A NAL unit: its header and its RBSP payload (emulation prevention bytes removed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NalUnit<'a> {
    /// Parsed header.
    pub header: NalHeader,
    /// Payload after the 2-byte header (RBSP, emulation prevention bytes removed).
    pub rbsp: Cow<'a, [u8]>,
}

impl<'a> NalUnit<'a> {
    /// Parses a NAL unit (without start code).
    pub fn parse(nal: &'a [u8]) -> Result<Self, Error> {
        Ok(Self {
            header: NalHeader::parse(nal)?,
            rbsp: unescape_rbsp(&nal[2..]),
        })
    }
}

/// Returns the byte offset of the first byte equal to `needle` in `data`, using a 64-bit SWAR
/// scan for fast throughput on long NAL units.
#[inline]
fn find_byte(data: &[u8], needle: u8) -> Option<usize> {
    let splat = u64::from(needle) * 0x0101_0101_0101_0101;
    let mut i = 0;
    while i + 8 <= data.len() {
        let w = u64::from_le_bytes([
            data[i],
            data[i + 1],
            data[i + 2],
            data[i + 3],
            data[i + 4],
            data[i + 5],
            data[i + 6],
            data[i + 7],
        ]);
        let x = w ^ splat;
        let m = x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
        if m != 0 {
            return Some(i + (m.trailing_zeros() as usize >> 3));
        }
        i += 8;
    }
    while i < data.len() {
        if data[i] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Removes emulation prevention bytes: every `00 00 03` becomes `00 00` (H.265 §7.4.2).
///
/// Encoders insert a `03` byte so that the payload never contains a start code (`00 00 01`).
/// Borrows the input when there is nothing to remove.
pub fn unescape_rbsp(data: &[u8]) -> Cow<'_, [u8]> {
    let mut out: Option<Vec<u8>> = None;
    let mut copied = 0usize;
    for p in emulation_prevention_bytes(data) {
        let v = out.get_or_insert_with(|| Vec::with_capacity(data.len()));
        v.extend_from_slice(&data[copied..p]);
        copied = p + 1;
    }
    match out {
        None => Cow::Borrowed(data),
        Some(mut v) => {
            v.extend_from_slice(&data[copied..]);
            Cow::Owned(v)
        }
    }
}

/// Positions of the bytes that [`unescape_rbsp`] removes.
pub(crate) fn emulation_prevention_bytes(data: &[u8]) -> impl Iterator<Item = usize> {
    let mut search = 2usize;
    std::iter::from_fn(move || {
        while search < data.len() {
            let Some(rel) = find_byte(&data[search..], 3) else {
                break;
            };
            let p = search + rel;
            if data[p - 1] == 0 && data[p - 2] == 0 {
                search = p + 3;
                return Some(p);
            }
            search = p + 1;
        }
        None
    })
}

/// Splits an Annex B byte stream (NAL units separated by `00 00 01` or `00 00 00 01`)
/// into NAL units, without start codes.
pub fn split_annex_b(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut search = 2usize;
    while search < stream.len() {
        let Some(rel) = find_byte(&stream[search..], 1) else {
            break;
        };
        let p = search + rel;
        if stream[p - 1] == 0 && stream[p - 2] == 0 {
            starts.push(p + 1);
            search = p + 3;
        } else {
            search = p + 1;
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|&s| s - 3)
        .chain(std::iter::once(stream.len()))
        .collect();
    starts.into_iter().zip(ends).map(move |(s, e)| {
        // Trailing zero bytes belong to the next 4-byte start code (or are padding).
        let mut e = e;
        while e > s && stream[e - 1] == 0 {
            e -= 1;
        }
        &stream[s..e]
    })
}

/// Splits an Annex B byte stream into access units (§7.4.2.4.4): each one holds the NAL units
/// of one picture, from the parameter sets, delimiter and prefix SEI before its first slice to
/// the suffix SEI and end of sequence or bitstream units after its slices. Each access unit is
/// a contiguous part of `stream`, start codes included, ready for
/// [`SequenceDecoder::decode`](crate::sequence::SequenceDecoder::decode).
pub fn access_units(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= stream.len() {
        if stream[i..i + 3] == [0, 0, 1] {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::new();
    let mut unit_start = 0;
    let mut has_slice = false;
    let mut last_vcl_layer_id: Option<u8> = None;
    // Start of the first NAL unit after the slices that opens the next access unit.
    let mut next_start: Option<usize> = None;
    for &at in &starts {
        let Some(&b0) = stream.get(at + 3) else { break };
        let b1 = stream.get(at + 4).copied().unwrap_or(1);
        let t = (b0 >> 1) & 63;
        let layer_id = ((b0 & 1) << 5) | (b1 >> 3);
        if t <= 31 {
            let first = stream.get(at + 5).is_some_and(|b| b & 0x80 != 0);
            if has_slice
                && (next_start.is_some()
                    || (first && last_vcl_layer_id.is_some_and(|prev| layer_id <= prev)))
            {
                let cut = next_start.unwrap_or(at);
                units.push(&stream[unit_start..cut]);
                unit_start = cut;
            }
            next_start = None;
            has_slice = true;
            last_vcl_layer_id = Some(layer_id);
        } else if has_slice
            && layer_id == 0
            && !matches!(t, 36..=38 | 40 | 45..=47)
            && next_start.is_none()
        {
            next_start = Some(at);
        }
    }
    if unit_start < stream.len() && has_slice {
        units.push(&stream[unit_start..]);
    }
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_units_start_at_parameter_sets_and_keep_suffix_sei() {
        // VPS, slice (first), suffix SEI, PPS, slice (first), slice (not first).
        let s: Vec<u8> = [
            &[0, 0, 1, 32 << 1, 1, 0][..],
            &[0, 0, 1, 19 << 1, 1, 0x80],
            &[0, 0, 1, 40 << 1, 1, 5],
            &[0, 0, 1, 34 << 1, 1, 7],
            &[0, 0, 1, 1 << 1, 1, 0x80],
            &[0, 0, 1, 1 << 1, 1, 0x00],
        ]
        .concat();
        let units = access_units(&s);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0], &s[..18]);
        assert_eq!(units[1], &s[18..]);
        assert!(access_units(&[]).is_empty());
    }

    #[test]
    fn access_units_keep_multilayer_slices_together() {
        let nal = |t: u8, layer: u8, payload: u8| -> Vec<u8> {
            let b0 = (t << 1) | (layer >> 5);
            let b1 = (layer << 3) | 1;
            vec![0, 0, 1, b0, b1, payload]
        };
        // AU 0: VPS(L0), IDR(L0, first), SPS(L1), PPS(L1), P(L1, first), suffix SEI(L1)
        // AU 1: TRAIL(L0, first), TRAIL(L1, first)
        let s: Vec<u8> = [
            nal(32, 0, 0x00),
            nal(19, 0, 0x80),
            nal(33, 1, 0x00),
            nal(34, 1, 0x00),
            nal(1, 1, 0x80),
            nal(40, 1, 0x55),
            nal(1, 0, 0x80),
            nal(1, 1, 0x80),
        ]
        .concat();
        let units = access_units(&s);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0], &s[..36]);
        assert_eq!(units[1], &s[36..]);
    }

    #[test]
    fn unescape_removes_emulation_bytes() {
        assert_eq!(
            &*unescape_rbsp(&[1, 0, 0, 3, 1, 0, 0, 3, 0]),
            &[1, 0, 0, 1, 0, 0, 0]
        );
        // `00 00 03 03`: only the first 03 is an emulation byte.
        assert_eq!(&*unescape_rbsp(&[0, 0, 3, 3]), &[0, 0, 3]);
    }

    #[test]
    fn unescape_borrows_when_clean() {
        assert!(matches!(unescape_rbsp(&[1, 2, 0, 0, 1]), Cow::Borrowed(_)));
    }

    #[test]
    fn nal_header_vps() {
        // 0x40 0x01: type 32 (VPS), layer 0, temporal_id_plus1 = 1.
        let h = NalHeader::parse(&[0x40, 0x01]).unwrap();
        assert_eq!(h.unit_type, NalUnitType::Vps);
        assert_eq!((h.layer_id, h.temporal_id), (0, 0));
    }

    #[test]
    fn nal_header_errors() {
        assert_eq!(NalHeader::parse(&[0x40]), Err(Error::UnexpectedEof));
        assert!(NalHeader::parse(&[0xC0, 0x01]).is_err());
        assert!(NalHeader::parse(&[0x40, 0x00]).is_err());
    }

    #[test]
    fn split_three_and_four_byte_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x40, 0x01, 0xAA, 0, 0, 1, 0x42, 0x01, 0, 0, 0, 1, 0x44, 0x01, 0xBB,
        ];
        let nals: Vec<_> = split_annex_b(&stream).collect();
        assert_eq!(
            nals,
            vec![&[0x40, 0x01, 0xAA][..], &[0x42, 0x01], &[0x44, 0x01, 0xBB]]
        );
    }

    #[test]
    fn nal_types_and_layers() {
        let header = |t: u8, layer: u8| NalHeader::parse(&[t << 1 | layer >> 5, layer << 3 | 2]);
        for (t, expected) in [
            (9, NalUnitType::OtherSlice(9)),
            (10, NalUnitType::Other(10)),
            (21, NalUnitType::IrapSlice(21)),
            (35, NalUnitType::AccessUnitDelimiter),
            (39, NalUnitType::PrefixSei),
            (40, NalUnitType::SuffixSei),
            (41, NalUnitType::Other(41)),
        ] {
            let h = header(t, 0b10_1011).unwrap();
            assert_eq!(h.unit_type, expected);
            assert_eq!((h.layer_id, h.temporal_id), (0b10_1011, 1));
        }
        assert!(is_read(&[40 << 1]) && !is_read(&[41 << 1]) && is_read(&[]));
    }

    #[test]
    fn access_units_of_a_layer_over_31_are_not_split() {
        // Layer 0, then layer 32, whose top bit is in the first byte of the header.
        let slice = |layer: u8| [0, 0, 1, 1 << 1 | layer >> 5, layer << 3 | 1, 0x80];
        let s = [slice(0), slice(32), slice(0), slice(32)].concat();
        assert_eq!(access_units(&s), [&s[..12], &s[12..]]);
        // Bytes after the last start code but no slice at all.
        assert!(access_units(&[0, 0, 1, 32 << 1, 1, 0]).is_empty());
    }

    #[test]
    fn a_nal_unit_may_be_empty() {
        let nals: Vec<_> = split_annex_b(&[0, 0, 1, 0, 0, 1, 0x40, 0, 0]).collect();
        assert_eq!(nals, [&[][..], &[0x40]]);
    }
}
