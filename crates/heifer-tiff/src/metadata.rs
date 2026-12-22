//! Metadata of a page: colour profile, XMP, EXIF, GPS, orientation, resolution and texts.

use crate::error::Error;
use crate::ifd::{Endian, Ifd, IfdEntry, Tiff};
use crate::tags::{Orientation, tag};
use crate::writer::{Tag, Value, ascii_tag, rational_tag, short_tag, start_file, write_first_ifd};

/// Metadata of a TIFF page.
///
/// [`exif`](Self::exif) holds everything that is about the picture rather than the file; the
/// fields after it are the most useful parts of it. When encoding, a field that is `Some`
/// replaces the one inside `exif`, and one that is `None` leaves it as it is. Metadata that were
/// read from a file and not changed are written back byte for byte.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Metadata {
    /// ICC profile of the pixels. The decoding functions do not apply it: without a colour
    /// conversion, a photo in a wide space such as Display P3 looks dull.
    pub icc: Option<Vec<u8>>,
    /// XMP packet.
    pub xmp: Option<Vec<u8>>,
    /// EXIF data, in the form HEIC and JPEG files have them: a TIFF structure of their own, that
    /// starts with `II*\0` or `MM\0*`. It has the EXIF and GPS tags of the page, its texts,
    /// orientation and resolution, and its IPTC, Photoshop and GeoTIFF blocks.
    ///
    /// An encoder also takes the `Exif\0\0` prefix of JPEG files. Maker notes are copied as they
    /// are, but those of some cameras point to places of the file they come from.
    pub exif: Option<Vec<u8>>,
    /// How to turn the image to display it. The pixels are not turned: neither by the decoding
    /// functions (see [`orient`](crate::orient)), nor by the encoder. Set it to
    /// [`Orientation::TopLeft`] to write turned pixels with the `exif` of their source.
    pub orientation: Option<Orientation>,
    /// Size of the pixels, for scans and printing.
    pub resolution: Option<Resolution>,
    /// What the image shows (`ImageDescription`).
    pub description: Option<String>,
    /// Maker of the camera or scanner.
    pub make: Option<String>,
    /// Model of the camera or scanner.
    pub model: Option<String>,
    /// Program that made the file.
    pub software: Option<String>,
    /// When the file was last changed, as `YYYY:MM:DD HH:MM:SS`.
    pub date_time: Option<String>,
    /// Who made the image.
    pub artist: Option<String>,
    /// Copyright notice.
    pub copyright: Option<String>,
}

/// Pixels per unit of length, as the fractions the file stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution {
    /// Pixels per unit in a row: numerator and denominator.
    pub x: (u32, u32),
    /// Pixels per unit in a column: numerator and denominator.
    pub y: (u32, u32),
    /// The unit.
    pub unit: ResolutionUnit,
}

/// Unit of a [`Resolution`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResolutionUnit {
    /// No unit: only the shape of the pixels means something.
    None,
    /// Inch.
    Inch,
    /// Centimetre.
    Centimeter,
}

impl Resolution {
    /// Square pixels, `dpi` to the inch.
    pub const fn from_dpi(dpi: u32) -> Self {
        Self {
            x: (dpi, 1),
            y: (dpi, 1),
            unit: ResolutionUnit::Inch,
        }
    }

    /// Pixels per inch in a row and in a column, unless they have no unit or a zero denominator.
    pub fn dpi(&self) -> Option<(f64, f64)> {
        let factor = match self.unit {
            ResolutionUnit::None => return None,
            ResolutionUnit::Inch => 1.0,
            ResolutionUnit::Centimeter => 2.54,
        };
        let value = |(numerator, denominator): (u32, u32)| {
            (denominator != 0).then(|| f64::from(numerator) / f64::from(denominator) * factor)
        };
        Some((value(self.x)?, value(self.y)?))
    }
}

/// The tags of the first level that describe the picture, and hold no offset.
fn is_descriptive(tag: u16) -> bool {
    matches!(
        tag,
        // DocumentName, ImageDescription, Make, Model, Orientation.
        269..=272 | tag::ORIENTATION
        // XResolution, YResolution, PageName, ResolutionUnit.
        | 282 | 283 | 285 | 296
        // Software, DateTime, Artist, HostComputer.
        | 305 | 306 | 315 | 316
        // Rating, RatingPercent.
        | 18246 | 18249
        // ModelPixelScale, IPTC, ModelTiepoint, ModelTransformation, Photoshop.
        | 33432 | 33550 | 33723 | 33922 | 34264 | 34377
        // GeoKeyDirectory, GeoDoubleParams, GeoAsciiParams.
        | 34735..=34737
        // XPTitle, XPComment, XPAuthor, XPKeywords, XPSubject.
        | 40091..=40095
        // GDAL_METADATA, GDAL_NODATA.
        | 42112 | 42113
    )
}

/// Reads the metadata of a page.
pub(crate) fn read(tiff: &Tiff<'_>, page: &Ifd) -> Result<Metadata, Error> {
    let blob = |tag| {
        let entry = page.entry(tag);
        entry
            .map(|entry| entry.bytes(tiff.data).map(<[u8]>::to_vec))
            .transpose()
    };
    let mut tags = picture_tags(tiff, page, tiff.endian);
    let mut metadata = fields(&tags, tiff.endian);
    metadata.icc = blob(tag::ICC_PROFILE)?;
    metadata.xmp = blob(tag::XMP)?;
    // Most files have this one without any other metadata.
    if metadata.orientation == Some(Orientation::TopLeft) {
        tags.retain(|tag| tag.tag != tag::ORIENTATION);
    }
    if !tags.is_empty() {
        let mut out = start_file(tiff.endian);
        write_first_ifd(&mut out, tiff.endian, &tags)?;
        metadata.exif = Some(out);
    }
    Ok(metadata)
}

/// The tags to add to a page, their values in the byte order of the file to write.
pub(crate) fn to_tags(metadata: &Metadata, endian: Endian) -> Result<Vec<Tag>, Error> {
    let mut tags = match &metadata.exif {
        Some(exif) => {
            let exif = exif.strip_prefix(b"Exif\0\0").unwrap_or(exif);
            let invalid = |_| Error::InvalidImage("exif is not a TIFF structure");
            let tiff = Tiff::parse(exif).map_err(invalid)?;
            let ifd = tiff.ifd(tiff.first_ifd).map_err(invalid)?;
            picture_tags(&tiff, &ifd, endian)
        }
        None => Vec::new(),
    };
    // A field that says the same as the tag leaves it alone: it may not have all its bytes.
    let old = fields(&tags, endian);
    let mut set = |tag: Tag| {
        tags.retain(|old| old.tag != tag.tag);
        tags.push(tag);
    };
    if let Some(orientation) = metadata.orientation
        && metadata.orientation != old.orientation
    {
        set(short_tag(tag::ORIENTATION, &[orientation.code()], endian));
    }
    if let Some(resolution) = metadata.resolution
        && metadata.resolution != old.resolution
    {
        let unit = match resolution.unit {
            ResolutionUnit::None => 1,
            ResolutionUnit::Inch => 2,
            ResolutionUnit::Centimeter => 3,
        };
        set(rational_tag(tag::X_RESOLUTION, resolution.x, endian));
        set(rational_tag(tag::Y_RESOLUTION, resolution.y, endian));
        set(short_tag(tag::RESOLUTION_UNIT, &[unit], endian));
    }
    for (tag, new, old) in [
        (
            tag::IMAGE_DESCRIPTION,
            &metadata.description,
            &old.description,
        ),
        (tag::MAKE, &metadata.make, &old.make),
        (tag::MODEL, &metadata.model, &old.model),
        (tag::SOFTWARE, &metadata.software, &old.software),
        (tag::DATE_TIME, &metadata.date_time, &old.date_time),
        (tag::ARTIST, &metadata.artist, &old.artist),
        (tag::COPYRIGHT, &metadata.copyright, &old.copyright),
    ] {
        if let Some(text) = new
            && new != old
        {
            set(ascii_tag(tag, text));
        }
    }
    let blobs = [
        (tag::XMP, 1, &metadata.xmp),
        (tag::ICC_PROFILE, 7, &metadata.icc),
    ];
    for (tag, field_type, blob) in blobs {
        if let Some(bytes) = blob {
            set(Tag {
                tag,
                field_type,
                count: bytes.len(),
                value: Value::Bytes(bytes.clone()),
            });
        }
    }
    Ok(tags)
}

/// The tags about the picture, with their EXIF, GPS and interoperability directories. What cannot
/// be read is left out: a damaged comment is no reason to lose the rest.
fn picture_tags(tiff: &Tiff<'_>, page: &Ifd, to: Endian) -> Vec<Tag> {
    // Tags may point to the same bytes over and over, to make a small file use a lot of memory.
    let mut budget = tiff.data.len();
    let mut tags = copy_tags(tiff, page, to, &mut budget, is_descriptive);
    let mut directory = |parent: &Ifd, tag: u16| {
        let entry = parent.entry(tag)?;
        let offset = entry.u64_values(tiff.data, tiff.endian, "").ok()?;
        let ifd = tiff.ifd(*offset.first()?).ok()?;
        let tags = copy_tags(tiff, &ifd, to, &mut budget, |tag| {
            tag != tag::INTEROPERABILITY_IFD
        });
        Some((ifd, tags))
    };
    let add = |parent: &mut Vec<Tag>, tag, children: Vec<Tag>| {
        if !children.is_empty() {
            parent.push(Tag {
                tag,
                field_type: 4,
                count: 1,
                value: Value::Directory(children),
            });
        }
    };
    if let Some((exif, mut exif_tags)) = directory(page, tag::EXIF_IFD) {
        if let Some((_, children)) = directory(&exif, tag::INTEROPERABILITY_IFD) {
            add(&mut exif_tags, tag::INTEROPERABILITY_IFD, children);
        }
        add(&mut tags, tag::EXIF_IFD, exif_tags);
    }
    if let Some((_, gps)) = directory(page, tag::GPS_IFD) {
        add(&mut tags, tag::GPS_IFD, gps);
    }
    tags
}

/// Copies the readable tags that `wanted` accepts, their values in the byte order `to`.
fn copy_tags(
    tiff: &Tiff<'_>,
    ifd: &Ifd,
    to: Endian,
    budget: &mut usize,
    wanted: impl Fn(u16) -> bool,
) -> Vec<Tag> {
    let mut tags: Vec<Tag> = Vec::new();
    let mut last = None;
    // In order, as the specification asks, so that a repeated tag follows itself.
    let mut entries: Vec<&IfdEntry> = ifd.entries.iter().collect();
    entries.sort_by_key(|entry| entry.tag);
    for entry in entries {
        // The 64-bit types are those of BigTIFF, which EXIF data cannot have.
        if !wanted(entry.tag) || entry.field_type > 13 || last == Some(entry.tag) {
            continue;
        }
        let Ok(bytes) = entry.bytes(tiff.data) else {
            continue;
        };
        if bytes.len() > *budget {
            continue;
        }
        *budget -= bytes.len();
        last = Some(entry.tag);
        let mut bytes = bytes.to_vec();
        if to != tiff.endian {
            let size = match entry.field_type {
                3 | 8 => 2,
                4 | 5 | 9 | 10 | 11 | 13 => 4,
                12 => 8,
                _ => 1,
            };
            for value in bytes.chunks_exact_mut(size) {
                value.reverse();
            }
        }
        tags.push(Tag {
            tag: entry.tag,
            field_type: entry.field_type,
            count: entry.count as usize,
            value: Value::Bytes(bytes),
        });
    }
    tags
}

/// The fields of [`Metadata`] that `tags` have.
fn fields(tags: &[Tag], endian: Endian) -> Metadata {
    let bytes = |wanted: u16, field_type: u16| {
        tags.iter().find_map(|tag| match &tag.value {
            Value::Bytes(bytes) if tag.tag == wanted && tag.field_type == field_type => {
                Some(bytes.as_slice())
            }
            _ => None,
        })
    };
    let short = |tag| Some(endian.u16(*bytes(tag, 3)?.first_chunk()?));
    let rational = |tag| {
        let [a, b, c, d, e, f, g, h] = *bytes(tag, 5)?.first_chunk()?;
        Some((endian.u32([a, b, c, d]), endian.u32([e, f, g, h])))
    };
    let resolution = || {
        Some(Resolution {
            x: rational(tag::X_RESOLUTION)?,
            y: rational(tag::Y_RESOLUTION)?,
            unit: match short(tag::RESOLUTION_UNIT) {
                Some(1) => ResolutionUnit::None,
                Some(3) => ResolutionUnit::Centimeter,
                _ => ResolutionUnit::Inch,
            },
        })
    };
    let text = |tag| {
        let mut bytes = bytes(tag, 2)?;
        while let [rest @ .., 0] = bytes {
            bytes = rest;
        }
        // The specification only has ASCII. Today's writers use UTF-8, older ones Latin-1.
        Some(match std::str::from_utf8(bytes) {
            Ok(text) => text.to_owned(),
            Err(_) => bytes.iter().map(|&byte| char::from(byte)).collect(),
        })
    };
    Metadata {
        icc: None,
        xmp: None,
        exif: None,
        orientation: short(tag::ORIENTATION).map(Orientation::from_u16),
        resolution: resolution(),
        description: text(tag::IMAGE_DESCRIPTION),
        make: text(tag::MAKE),
        model: text(tag::MODEL),
        software: text(tag::SOFTWARE),
        date_time: text(tag::DATE_TIME),
        artist: text(tag::ARTIST),
        copyright: text(tag::COPYRIGHT),
    }
}
