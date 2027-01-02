//! `mini`: the MinimizedImageBox of ISO/IEC 23008-12, a `meta` box and its data packed in a few
//! bytes. It is read into the items, properties and references that the `meta` box of the same
//! image would declare.

use crate::boxes::{
    ColorInfo, ConstructionMethod, ContentLightLevel, Extent, FileType, ItemLocation,
    ItemReference, MasteringDisplayColourVolume, Property, PropertyAssociation,
};
use crate::file::Item;
use crate::{Error, FourCC};

/// IDs that the specification gives to the items of a `mini` box.
const MAIN: u32 = 1;
const ALPHA: u32 = 2;
const EXIF: u32 = 6;
const XMP: u32 = 7;

/// What a `mini` box declares. Locations are relative to its content.
#[derive(Default)]
pub(crate) struct Mini {
    pub items: Vec<Item>,
    pub properties: Vec<Property>,
    pub references: Vec<ItemReference>,
}

/// Bit reader, most significant bit first.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn flag(&mut self) -> Result<bool, Error> {
        let byte = self.data.get(self.pos / 8).ok_or(Error::UnexpectedEof)?;
        let bit = byte >> (7 - self.pos % 8) & 1;
        self.pos += 1;
        Ok(bit == 1)
    }

    /// Up to 32 bits.
    fn bits(&mut self, count: u32) -> Result<u32, Error> {
        (0..count).try_fold(0, |v, _| Ok(v << 1 | u32::from(self.flag()?)))
    }

    /// A field of one of two widths.
    fn sized(&mut self, large: bool, long: u32, short: u32) -> Result<u32, Error> {
        self.bits(if large { long } else { short })
    }

    fn u16(&mut self) -> Result<u16, Error> {
        Ok(self.bits(16)? as u16)
    }

    fn fourcc(&mut self) -> Result<FourCC, Error> {
        Ok(FourCC(self.bits(32)?.to_be_bytes()))
    }

    fn skip(&mut self, count: u32) -> Result<(), Error> {
        (0..count).try_for_each(|_| self.flag().map(drop))
    }
}

/// Reads the HDR properties of the main image. heifer has no use for the colour volume (`cclv`),
/// viewing environments (`amve`, `reve`) and diffuse white (`ndwt`), so they are skipped.
fn hdr_properties(r: &mut Bits<'_>) -> Result<Vec<Property>, Error> {
    let [clli, mdcv, cclv, amve, reve, ndwt] = {
        let mut flags = [false; 6];
        for f in &mut flags {
            *f = r.flag()?;
        }
        flags
    };
    let mut out = Vec::new();
    if clli {
        out.push(Property::ContentLightLevel(ContentLightLevel::new(
            r.u16()?,
            r.u16()?,
        )));
    }
    if mdcv {
        let mut point = || Ok::<_, Error>((r.u16()?, r.u16()?));
        let primaries = [point()?, point()?, point()?];
        let white = point()?;
        out.push(Property::MasteringDisplayColourVolume(
            MasteringDisplayColourVolume::new(primaries, white, r.bits(32)?, r.bits(32)?),
        ));
    }
    if cclv {
        r.skip(2)?;
        let [primaries, min, max, average] = [r.flag()?, r.flag()?, r.flag()?, r.flag()?];
        r.skip(2)?;
        let values = [min, max, average].map(u32::from).iter().sum::<u32>();
        r.skip(192 * u32::from(primaries) + 32 * values)?;
    }
    r.skip(64 * u32::from(amve) + 128 * u32::from(reve) + 32 * u32::from(ndwt))?;
    Ok(out)
}

impl Mini {
    /// Parses the content of a `mini` box.
    pub(crate) fn parse(content: &[u8], file_type: &FileType) -> Result<Self, Error> {
        let r = &mut Bits {
            data: content,
            pos: 0,
        };
        if r.bits(2)? != 0 {
            return Err(Error::Unimplemented("version of the `mini` box"));
        }
        let explicit_codec = r.flag()?;
        let float = r.flag()?;
        let full_range = r.flag()?;
        let has_alpha = r.flag()?;
        let explicit_cicp = r.flag()?;
        let has_hdr = r.flag()?;
        let has_icc = r.flag()?;
        let has_exif = r.flag()?;
        let has_xmp = r.flag()?;
        let chroma = r.bits(2)?; // 0 monochrome, 1 4:2:0, 2 4:2:2, 3 4:4:4
        let orientation = r.bits(3)? + 1; // as in EXIF
        let large = r.flag()?;
        let width = r.sized(large, 15, 7)? + 1;
        let height = r.sized(large, 15, 7)? + 1;
        // Position of the chroma samples: the coded picture tells it too.
        r.skip([0, 2, 1, 0][chroma as usize])?;
        if float {
            return Err(Error::Unimplemented("floating-point samples in `mini`"));
        }
        let bit_depth = if r.flag()? { 9 + r.bits(3)? as u8 } else { 8 };
        let premultiplied = has_alpha && r.flag()?;
        let (primaries, transfer, matrix) = if explicit_cicp {
            let (primaries, transfer) = (r.bits(8)? as u16, r.bits(8)? as u16);
            (
                primaries,
                transfer,
                if chroma == 0 { 2 } else { r.bits(8)? as u16 },
            )
        } else {
            let (primaries, transfer) = if has_icc { (2, 2) } else { (1, 13) };
            (primaries, transfer, if chroma == 0 { 2 } else { 6 })
        };
        let (item_type, config_type) = if explicit_codec {
            (r.fourcc()?, r.fourcc()?)
        } else {
            // The minor version is a brand, which names the codec.
            match &file_type.minor_version.to_be_bytes() {
                b"heic" | b"heix" => (FourCC(*b"hvc1"), FourCC(*b"hvcC")),
                b"avif" => (FourCC(*b"av01"), FourCC(*b"av1C")),
                _ => return Err(Error::Unimplemented("codec of the `mini` box")),
            }
        };
        let mut hdr = Vec::new();
        if has_hdr {
            if r.flag()? {
                return Err(Error::Unimplemented("gain map in a `mini` box"));
            }
            hdr = hdr_properties(r)?;
        }

        let large_metadata = (has_icc || has_exif || has_xmp) && r.flag()?;
        let large_config = r.flag()?;
        let large_data = r.flag()?;
        // Sizes that cannot be zero are stored minus one.
        let icc_size = match has_icc {
            true => r.sized(large_metadata, 20, 10)? + 1,
            false => 0,
        };
        let config_size = r.sized(large_config, 12, 3)?;
        let data_size = r.sized(large_data, 28, 15)? + 1;
        let alpha_size = match has_alpha {
            true => r.sized(large_data, 28, 15)?,
            false => 0,
        };
        let alpha_config_size = match alpha_size {
            0 => 0,
            _ => r.sized(large_config, 12, 3)?,
        };
        let compressed = (has_exif || has_xmp) && r.flag()?;
        let mut metadata_size = |present: bool| match present {
            true => Ok::<_, Error>(r.sized(large_metadata, 20, 10)? + 1),
            false => Ok(0),
        };
        let (exif_size, xmp_size) = (metadata_size(has_exif)?, metadata_size(has_xmp)?);

        // The chunks follow, from the next byte on.
        let mut at = r.pos.div_ceil(8);
        let mut chunk = |size: u32| {
            let start = at;
            at = usize::try_from(size)
                .ok()
                .and_then(|size| start.checked_add(size))
                .filter(|&end| end <= content.len())
                .ok_or(Error::UnexpectedEof)?;
            Ok::<_, Error>(start..at)
        };
        let config = &content[chunk(config_size)?];
        let alpha_config = &content[chunk(alpha_config_size)?];
        let icc = &content[chunk(icc_size)?];
        let alpha_data = chunk(alpha_size)?;
        let data = chunk(data_size)?;
        let exif = chunk(exif_size)?;
        let xmp = chunk(xmp_size)?;

        let mut mini = Self::default();
        let channels = if chroma == 0 { 1 } else { 3 };
        let mut main = vec![
            Property::parse(config_type, config)?,
            Property::ImageSize { width, height },
            Property::PixelInfo(vec![bit_depth; channels]),
            Property::Color(ColorInfo::Nclx {
                primaries,
                transfer,
                matrix,
                full_range,
            }),
        ];
        if has_icc {
            main.push(Property::Color(ColorInfo::Icc(icc.to_vec())));
        }
        main.append(&mut hdr);
        let (quarters, mirror) = orientation_transforms(orientation as u16);
        let mut transforms = Vec::new();
        if quarters != 0 {
            transforms.push(Property::Rotation(quarters));
        }
        transforms.extend(mirror.map(Property::Mirror));
        main.extend(transforms.iter().cloned());
        mini.add(MAIN, item_type, main, data);

        if !alpha_data.is_empty() {
            let config = match alpha_config {
                [] => config,
                own => own,
            };
            let mut alpha = vec![
                Property::parse(config_type, config)?,
                Property::ImageSize { width, height },
                Property::PixelInfo(vec![bit_depth]),
                Property::AuxiliaryType("urn:mpeg:mpegB:cicp:systems:auxiliary:alpha".into()),
            ];
            alpha.append(&mut transforms);
            mini.add(ALPHA, item_type, alpha, alpha_data);
            mini.refer(b"auxl", ALPHA, MAIN);
            if premultiplied {
                mini.refer(b"prem", MAIN, ALPHA);
            }
        }
        // Compressed metadata is left out: the image can be shown without it.
        if has_exif && !compressed {
            mini.add(EXIF, FourCC(*b"Exif"), Vec::new(), exif);
            mini.refer(b"cdsc", EXIF, MAIN);
        }
        if has_xmp && !compressed {
            mini.add(XMP, FourCC(*b"mime"), Vec::new(), xmp);
            if let Some(item) = mini.items.last_mut() {
                item.content_type = Some("application/rdf+xml".into());
            }
            mini.refer(b"cdsc", XMP, MAIN);
        }
        Ok(mini)
    }

    fn add(
        &mut self,
        id: u32,
        item_type: FourCC,
        mut properties: Vec<Property>,
        data: std::ops::Range<usize>,
    ) {
        let first = self.properties.len() + 1;
        self.items.push(Item {
            id,
            item_type,
            name: String::new(),
            hidden: false,
            content_type: None,
            properties: (first..first + properties.len())
                .map(|index| PropertyAssociation {
                    index: index as u16,
                    essential: true,
                })
                .collect(),
            location: Some(ItemLocation {
                id,
                construction_method: ConstructionMethod::Idat,
                extents: vec![Extent {
                    offset: data.start as u64,
                    length: data.len() as u64,
                    index: 0,
                }],
            }),
        });
        self.properties.append(&mut properties);
    }

    fn refer(&mut self, ref_type: &[u8; 4], from: u32, to: u32) {
        self.references.push(ItemReference {
            ref_type: FourCC(*ref_type),
            from,
            to: vec![to],
        });
    }
}

/// An EXIF orientation as an anti-clockwise rotation, in quarters, then a mirroring that exchanges
/// top and bottom (`true`) or left and right.
pub(crate) fn orientation_transforms(orientation: u16) -> (u8, Option<bool>) {
    match orientation {
        2 => (0, Some(false)),
        3 => (2, None),
        4 => (0, Some(true)),
        5 => (1, Some(true)),
        6 => (3, None),
        7 => (1, Some(false)),
        8 => (1, None),
        _ => (0, None),
    }
}

#[cfg(test)]
mod tests {
    use crate::boxes::{ColorInfo, Property};
    use crate::{Error, FourCC, HeifFile};

    /// `(value, bits)` fields, most significant bit first, padded to a byte.
    fn pack(fields: &[(u32, u32)]) -> Vec<u8> {
        let bits: Vec<u8> = fields
            .iter()
            .flat_map(|&(v, n)| (0..n).rev().map(move |i| (v >> i & 1) as u8))
            .collect();
        let byte = |b: &[u8]| (0..8).fold(0, |v, i| v << 1 | b.get(i).copied().unwrap_or(0));
        bits.chunks(8).map(byte).collect()
    }

    fn file(codec: &[u8; 4], content: &[u8]) -> Vec<u8> {
        let mut out = [&b"\0\0\0\x10ftypmif3"[..], codec].concat();
        out.extend((content.len() as u32 + 8).to_be_bytes());
        out.extend_from_slice(b"mini");
        out.extend_from_slice(content);
        out
    }

    /// Every optional field but those of a gain map: 10-bit 4:2:0 AV1 with premultiplied alpha.
    fn full() -> Vec<u8> {
        let mut fields = vec![(0, 2), (1, 1), (0, 1), (0, 1), (1, 1), (1, 1), (1, 1)];
        fields.extend([(1, 1), (1, 1), (1, 1), (1, 2), (6, 3)]); // ICC, EXIF, XMP, 4:2:0, 7
        fields.extend([(1, 1), (299, 15), (199, 15), (0, 1), (1, 1)]);
        fields.extend([(1, 1), (1, 3), (1, 1), (9, 8), (16, 8), (9, 8)]);
        fields.extend(["av01", "av1C"].map(|t| {
            let t = t.as_bytes();
            (u32::from_be_bytes([t[0], t[1], t[2], t[3]]), 32)
        }));
        // HDR without gain map: `clli`, `mdcv`, `cclv` with a maximum only, and the others.
        fields.extend([(0, 1), (0b11_1111, 6), (1000, 16), (400, 16)]);
        fields.extend((1..=8).map(|v| (v, 16)));
        fields.extend([(10_000_000, 32), (50, 32)]);
        fields.extend([(0b0001_0000, 8), (7, 32), (7, 32), (7, 32), (7, 32)]);
        fields.extend([(7, 32), (7, 32), (7, 32), (7, 32)]);
        fields.extend([
            (0, 1),
            (0, 1),
            (0, 1),
            (2, 10),
            (4, 3),
            (4, 15),
            (3, 15),
            (0, 3),
        ]);
        fields.extend([(0, 1), (7, 10), (4, 10)]);
        let mut out = pack(&fields);
        for chunk in ["CONF", "icc", "ALP", "IMAGE", "II*\0exif", "<xmp>"] {
            out.extend_from_slice(chunk.as_bytes());
        }
        out
    }

    #[test]
    fn every_field_is_read() {
        let bytes = file(b"test", &full());
        let file = HeifFile::parse(&bytes).unwrap();
        assert_eq!(file.primary_item().unwrap().item_type, FourCC(*b"av01"));
        let properties: Vec<_> = file.item_properties(1).unwrap().cloned().collect();
        assert_eq!(
            properties[..5],
            [
                Property::Unknown(FourCC(*b"av1C"), b"CONF".to_vec()),
                Property::ImageSize {
                    width: 300,
                    height: 200
                },
                Property::PixelInfo(vec![10; 3]),
                Property::Color(ColorInfo::Nclx {
                    primaries: 9,
                    transfer: 16,
                    matrix: 9,
                    full_range: false
                }),
                Property::Color(ColorInfo::Icc(b"icc".to_vec())),
            ]
        );
        let Property::ContentLightLevel(light) = &properties[5] else {
            panic!("no clli")
        };
        assert_eq!(light.max_content_light_level, 1000);
        let Property::MasteringDisplayColourVolume(volume) = &properties[6] else {
            panic!("no mdcv")
        };
        assert_eq!(volume.white_point, (7, 8));
        assert_eq!(volume.min_display_mastering_luminance, 50);
        // EXIF orientation 7.
        assert_eq!(
            properties[7..],
            [Property::Rotation(1), Property::Mirror(false)]
        );
        assert_eq!(&*file.item_data(1).unwrap(), b"IMAGE");
        assert_eq!(file.auxiliary_items(1), [2]);
        assert_eq!(&*file.item_data(2).unwrap(), b"ALP");
        assert_eq!(file.referenced_items(1, b"prem"), [2]);
        assert_eq!(file.exif(1).unwrap().unwrap(), b"II*\0exif");
        assert_eq!(file.xmp(1).unwrap().unwrap(), b"<xmp>");
        assert_eq!(file.top_level_image_ids(), [1]);
    }

    #[test]
    fn truncated_boxes_are_errors() {
        let content = full();
        for n in 0..content.len() {
            let bytes = file(b"avif", &content[..n]);
            assert_eq!(
                HeifFile::parse(&bytes).unwrap_err(),
                Error::UnexpectedEof,
                "{n}"
            );
        }
        // An unknown version, and a codec that nothing names.
        assert!(HeifFile::parse(&file(b"avif", &[0xC0; 64])).is_err());
        assert!(HeifFile::parse(&file(b"abcd", &[0; 64])).is_err());
    }

    #[test]
    fn implicit_brands_orientations_and_compressed_metadata() {
        // Check orientations 2, 3 and 8 directly.
        assert_eq!(super::orientation_transforms(2), (0, Some(false)));
        assert_eq!(super::orientation_transforms(3), (2, None));
        assert_eq!(super::orientation_transforms(8), (1, None));

        // Minimal image with implicit codec from minor_version (heic and avif) and compressed EXIF.
        let make_content = |large_config: bool, config: &[u8]| {
            let config_bits = if large_config { 12 } else { 3 };
            let fields = vec![
                (0, 2),                       // version 0
                (0, 1),                       // explicit_codec = false
                (0, 1),                       // float = false
                (0, 1),                       // full_range = false
                (0, 1),                       // has_alpha = false
                (0, 1),                       // explicit_cicp = false
                (0, 1),                       // has_hdr = false
                (0, 1),                       // has_icc = false
                (1, 1),                       // has_exif = true
                (0, 1),                       // has_xmp = false
                (1, 2),                       // 4:2:0
                (1, 3),                       // orientation 2
                (0, 1),                       // large = false
                (7, 7),                       // width = 8
                (7, 7),                       // height = 8
                (0, 2),                       // chroma loc
                (0, 1),                       // 8-bit
                (0, 1),                       // large_metadata = false
                (u32::from(large_config), 1), // large_config
                (0, 1),                       // large_data = false
                (config.len() as u32, config_bits),
                (3, 15), // data_size = 4 (stored - 1)
                (1, 1),  // compressed = true (metadata omitted)
                (3, 10), // exif_size = 4 (stored - 1)
            ];
            let mut content = pack(&fields);
            content.extend_from_slice(config);
            content.extend_from_slice(b"DATAEXIF");
            content
        };

        let mut hvcc = vec![1];
        hvcc.extend_from_slice(&[0; 22]);
        let heic_bytes = file(b"heic", &make_content(true, &hvcc));
        let heic = HeifFile::parse(&heic_bytes).unwrap();
        assert_eq!(heic.primary_item().unwrap().item_type, FourCC(*b"hvc1"));
        assert_eq!(heic.exif(1).unwrap(), None);
        let props: Vec<_> = heic.item_properties(1).unwrap().cloned().collect();
        assert!(props.contains(&Property::Mirror(false)));

        let av1c = [0x81, 0x08, 0x0C, 0x00];
        let avif_bytes = file(b"avif", &make_content(false, &av1c));
        let avif = HeifFile::parse(&avif_bytes).unwrap();
        assert_eq!(avif.primary_item().unwrap().item_type, FourCC(*b"av01"));

        // Verify hdr_properties parses cclv with primaries+min+max+average and amve/reve/ndwt.
        let mut hfields = vec![(0b11_1111, 6), (500, 16), (200, 16)];
        hfields.extend([
            (100, 16),
            (200, 16),
            (300, 16),
            (400, 16),
            (500, 16),
            (600, 16),
            (700, 16),
            (800, 16),
        ]);
        hfields.extend([(9_000_000, 32), (100, 32)]);
        hfields.extend([(0b0011_1100, 8)]); // cclv: primaries, min, max, average
        let mut hbytes = pack(&hfields);
        // 192 bits (24 bytes) primaries + 3*32 (12 bytes) + 64/8 + 128/8 + 32/8 = 64 bytes
        hbytes.resize(hbytes.len() + 24 + 12 + 8 + 16 + 4, 0);
        let mut r = crate::mini::Bits {
            data: &hbytes,
            pos: 0,
        };
        let props = crate::mini::hdr_properties(&mut r).unwrap();
        let Property::MasteringDisplayColourVolume(mdcv) = props[1] else {
            panic!("expected mdcv");
        };
        assert_eq!(mdcv.display_primaries, [(100, 200), (300, 400), (500, 600)]);
        assert_eq!(mdcv.white_point, (700, 800));
        assert_eq!(mdcv.max_display_mastering_luminance, 9_000_000);
        assert_eq!(mdcv.min_display_mastering_luminance, 100);
    }
}
