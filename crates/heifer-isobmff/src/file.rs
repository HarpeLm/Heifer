//! High-level view of a HEIF file: items, their properties, references and data.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::boxes::{
    self, Av1Config, ComponentDescriptions, ConstructionMethod, FileType, Grid, HevcConfig,
    ItemLocation, ItemReference, Property, PropertyAssociation, UncompressedConfig,
};
use crate::mini::Mini;
use crate::{BoxIter, Error, FourCC};

/// Identifier of an item inside a HEIF file.
pub type ItemId = u32;

/// An item: an image, a tile, a thumbnail, EXIF metadata...
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Item {
    /// Item ID.
    pub id: ItemId,
    /// Item type, e.g. `hvc1`, `grid`, `Exif`.
    pub item_type: FourCC,
    /// Item name (often empty).
    pub name: String,
    /// Whether the item is hidden (e.g. grid tiles).
    pub hidden: bool,
    /// MIME content type, for `mime` items (e.g. `application/rdf+xml` for XMP).
    pub content_type: Option<String>,
    /// Associated properties (indices into [`HeifFile::properties`]).
    pub properties: Vec<PropertyAssociation>,
    /// Where the item data is stored, if it has any.
    pub location: Option<ItemLocation>,
}

/// A parsed HEIF file. Item data is borrowed from the input buffer.
#[derive(Debug, Clone)]
pub struct HeifFile<'a> {
    data: &'a [u8],
    /// The `ftyp` box.
    pub file_type: FileType,
    /// ID of the primary item (the image to display).
    pub primary_id: ItemId,
    /// All items, in declaration order.
    pub items: Vec<Item>,
    /// All properties from `ipco`, in order.
    pub properties: Vec<Property>,
    /// All item references from `iref`.
    pub references: Vec<ItemReference>,
    idat: Option<&'a [u8]>,
    /// Subtype bytes of each `ipco` property (`Some` for `auxC` only), by property index - 1.
    auxiliary_type_data: Vec<Option<Vec<u8>>>,
    /// Why some properties do not parse, by property index - 1: an error for the items that have
    /// them only.
    malformed: BTreeMap<usize, Error>,
    /// Position of each item in `items` when parsed: lookups were linear, and done per item.
    index: HashMap<ItemId, usize>,
    /// First `references` entry for `(from, ref_type)`, matching `referenced_items`.
    refs_from: HashMap<(ItemId, FourCC), usize>,
    /// Sources referencing `(to, ref_type)` in declaration order, matching `referencing_items`.
    refs_to: HashMap<(ItemId, FourCC), Vec<ItemId>>,
    /// Length of `references` when `refs_from`/`refs_to` were built (falls back to linear scan
    /// if the public `references` field is mutated after parsing).
    refs_indexed_len: usize,
    /// Bytes copied to build the sources of the items made from other items.
    copied: HashMap<ItemId, u64>,
}

impl<'a> HeifFile<'a> {
    /// Parses the container structure of a HEIF file. A file with a `mini` box (brand `mif3`)
    /// gives the items and properties that a `meta` box would declare for the same image.
    pub fn parse(data: &'a [u8]) -> Result<Self, Error> {
        let mut file_type = None;
        let mut metas = Vec::new();
        let mut mini = None;
        for b in crate::header::top_level_boxes(data) {
            let b = b?;
            match &b.header.box_type.0 {
                b"ftyp" => file_type = Some(FileType::parse(b.content)?),
                b"meta" => metas.push(b.content),
                b"mini" => mini = Some(b.content),
                _ => {}
            }
        }
        let file_type = file_type.ok_or(Error::MissingBox(FourCC(*b"ftyp")))?;
        let meta = image_meta(&metas).map(|i| metas[i]);
        if let (None, Some(content)) = (meta, mini) {
            let Mini {
                items,
                properties,
                references,
            } = Mini::parse(content, &file_type)?;
            let (refs_from, refs_to) = index_references(&references);
            let refs_indexed_len = references.len();
            return Ok(Self {
                data,
                file_type,
                primary_id: items[0].id,
                index: index_items(&items),
                refs_from,
                refs_to,
                refs_indexed_len,
                copied: HashMap::new(),
                items,
                auxiliary_type_data: vec![None; properties.len()],
                malformed: BTreeMap::new(),
                properties,
                references,
                idat: Some(content),
            });
        }
        let meta = meta.ok_or(Error::MissingBox(FourCC(*b"meta")))?;
        // `meta` is a FullBox: skip version and flags.
        let meta = meta.get(4..).ok_or(Error::UnexpectedEof)?;

        let mut handler = None;
        let mut primary_id = None;
        let mut infos = Vec::new();
        let mut locations = Vec::new();
        let mut references = Vec::new();
        let mut properties = Vec::new();
        let mut auxiliary_type_data = Vec::new();
        let mut malformed = BTreeMap::new();
        let mut associations = Vec::new();
        let mut idat = None;

        for b in BoxIter::new(meta) {
            let b = b?;
            match &b.header.box_type.0 {
                b"hdlr" => handler = Some(boxes::parse_handler(b.content)?),
                b"pitm" => primary_id = Some(boxes::parse_primary_item(b.content)?),
                b"iinf" => infos = boxes::parse_item_infos(b.content)?,
                b"iloc" => locations = boxes::parse_item_locations(b.content)?,
                b"iref" => references = boxes::parse_item_references(b.content)?,
                b"idat" => idat = Some(b.content),
                b"iprp" => {
                    for child in BoxIter::new(b.content) {
                        let child = child?;
                        match &child.header.box_type.0 {
                            b"ipco" => {
                                let parsed = boxes::parse_property_container_with_aux_subtypes(
                                    child.content,
                                )?;
                                properties = parsed.properties;
                                auxiliary_type_data = parsed.auxiliary_subtypes;
                                malformed = parsed.malformed;
                            }
                            b"ipma" => associations
                                .extend(boxes::parse_property_associations(child.content)?),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }

        let handler = handler.ok_or(Error::MissingBox(FourCC(*b"hdlr")))?;

        // Index by ID, keeping the first entry as the linear search did: a lookup per item made
        // assembly quadratic in the number of `infe` boxes.
        let mut associations_by_id = HashMap::new();
        for (id, a) in associations {
            associations_by_id.entry(id).or_insert(a);
        }
        let mut locations_by_id = HashMap::new();
        for l in locations {
            locations_by_id.entry(l.id).or_insert(l);
        }
        // Item IDs are unique (ISO/IEC 14496-12 8.11.6). Keep the first of duplicates: each copy
        // would otherwise clone the same location, so a few bytes of `infe` multiplied a large
        // `iloc` into gigabytes.
        let mut seen = HashSet::new();
        let items: Vec<Item> = infos
            .into_iter()
            .filter(|info| seen.insert(info.id))
            .map(|info| Item {
                id: info.id,
                properties: associations_by_id.remove(&info.id).unwrap_or_default(),
                location: locations_by_id
                    .remove(&info.id)
                    .map(|l| without_empty_metadata(l, info.item_type)),
                item_type: info.item_type,
                name: info.name,
                hidden: info.hidden,
                content_type: info.content_type,
            })
            .collect();

        // Some tools leave `pitm` out.
        let primary_id = primary_id
            .or_else(|| displayed_images(&items, &references).next())
            .ok_or(Error::MissingBox(FourCC(*b"pitm")))?;
        let primary = items.iter().find(|i| i.id == primary_id);
        let primary = primary.ok_or(Error::UnknownItem(primary_id))?;
        // Others leave the handler empty: what matters is that the items are images.
        if handler.0 != *b"pict" && !is_image_item(primary.item_type) {
            return Err(Error::InvalidBox {
                box_type: FourCC(*b"hdlr"),
                reason: "handler type is not `pict`",
            });
        }
        for item in &items {
            for a in &item.properties {
                if usize::from(a.index) > properties.len() {
                    return Err(Error::InvalidBox {
                        box_type: FourCC(*b"ipma"),
                        reason: "property index out of range",
                    });
                }
            }
        }

        let (refs_from, refs_to) = index_references(&references);
        let refs_indexed_len = references.len();
        let mut file = Self {
            data,
            file_type,
            primary_id,
            index: index_items(&items),
            refs_from,
            refs_to,
            refs_indexed_len,
            items,
            properties,
            references,
            idat,
            auxiliary_type_data,
            malformed,
            copied: HashMap::new(),
        };
        file.copied = file.copied_bytes();
        Ok(file)
    }

    /// For each item made from others, the bytes that [`item_data`](Self::item_data) copies to
    /// build them, at every call.
    fn copied_bytes(&self) -> HashMap<ItemId, u64> {
        let extents = |id| {
            let location = self.item(id).ok().and_then(|i| i.location.as_ref());
            location.map_or(&[][..], |l| &l.extents)
        };
        let built = |i: &&Item| {
            let location = i.location.as_ref();
            location.is_some_and(|l| l.construction_method == ConstructionMethod::Item)
        };
        // The sources of each item, and what joining the extents of each of them copies.
        let mut joined = HashMap::new();
        let mut items = Vec::new();
        for item in self.items.iter().filter(built) {
            let references = self.referenced_items(item.id, b"iloc");
            let mut used: Vec<u64> = extents(item.id).iter().map(|e| e.index.max(1)).collect();
            used.sort_unstable();
            used.dedup();
            let sources: Vec<ItemId> = used
                .iter()
                .filter_map(|&i| references.get(usize::try_from(i - 1).ok()?).copied())
                .collect();
            for &id in &sources {
                joined.entry(id).or_insert_with(|| match extents(id) {
                    [_] => 0,
                    extents => self.extents_size(extents),
                });
            }
            items.push((item.id, sources));
        }
        // One round for each level of items made from items.
        let mut copied: HashMap<ItemId, u64> = HashMap::new();
        for _ in 0..MAX_CONSTRUCTION_DEPTH {
            let of = |id: ItemId| {
                let below = copied.get(&id).copied().unwrap_or(0);
                below.saturating_add(joined[&id])
            };
            let next = |(id, sources): &(ItemId, Vec<ItemId>)| {
                (
                    *id,
                    sources
                        .iter()
                        .map(|&id| of(id))
                        .fold(0, u64::saturating_add),
                )
            };
            copied = items.iter().map(next).collect();
        }
        copied
    }

    /// Returns the item with the given ID.
    pub fn item(&self, id: ItemId) -> Result<&Item, Error> {
        // `items` is public: fall back to a search if it changed since parsing.
        match self.index.get(&id).and_then(|&i| self.items.get(i)) {
            Some(item) if item.id == id => Ok(item),
            _ => self
                .items
                .iter()
                .find(|i| i.id == id)
                .ok_or(Error::UnknownItem(id)),
        }
    }

    /// Returns the primary item.
    pub fn primary_item(&self) -> Result<&Item, Error> {
        self.item(self.primary_id)
    }

    /// Properties associated with an item, in association order. An error if one of them does not
    /// parse, unless it only describes the image (`clli`, `mdcv`, `pixi`).
    pub fn item_properties(&self, id: ItemId) -> Result<impl Iterator<Item = &Property>, Error> {
        let item = self.item(id)?;
        let mut indices = item.properties.iter().map(|a| usize::from(a.index));
        if let Some(error) = indices.find_map(|i| self.malformed.get(&i.checked_sub(1)?)) {
            return Err(error.clone());
        }
        Ok(item
            .properties
            .iter()
            .filter(|a| a.index > 0)
            .map(|a| &self.properties[usize::from(a.index) - 1]))
    }

    /// Image size from the `ispe` property.
    pub fn image_size(&self, id: ItemId) -> Result<Option<(u32, u32)>, Error> {
        Ok(self.item_properties(id)?.find_map(|p| match p {
            Property::ImageSize { width, height } => Some((*width, *height)),
            _ => None,
        }))
    }

    /// HEVC decoder configuration from the `hvcC` property.
    pub fn hevc_config(&self, id: ItemId) -> Result<Option<&HevcConfig>, Error> {
        Ok(self.item_properties(id)?.find_map(|p| match p {
            Property::HevcConfig(c) => Some(c),
            _ => None,
        }))
    }

    /// AV1 codec configuration from the `av1C` property (AVIF).
    pub fn av1_config(&self, id: ItemId) -> Result<Option<Av1Config>, Error> {
        self.item_properties(id)?
            .find_map(|p| match p {
                Property::Unknown(FourCC([b'a', b'v', b'1', b'C']), data) => Some(data),
                _ => None,
            })
            .map(|data| Av1Config::parse(data))
            .transpose()
    }

    /// Uncompressed frame configuration from the `uncC` property (ISO/IEC 23001-17).
    pub fn uncompressed_config(&self, id: ItemId) -> Result<Option<&UncompressedConfig>, Error> {
        Ok(self.item_properties(id)?.find_map(|p| match p {
            Property::UncompressedConfig(config) => Some(config),
            _ => None,
        }))
    }

    /// Component descriptions from the `cmpd` property (ISO/IEC 23001-17).
    pub fn component_descriptions(
        &self,
        id: ItemId,
    ) -> Result<Option<ComponentDescriptions>, Error> {
        Ok(self.item_properties(id)?.find_map(|p| match p {
            Property::ComponentDescriptions(descriptions) => Some(descriptions.clone()),
            _ => None,
        }))
    }

    /// Items referenced by `from` with the given reference type (e.g. `dimg` for grid tiles).
    pub fn referenced_items(&self, from: ItemId, ref_type: &[u8; 4]) -> &[ItemId] {
        let kind = FourCC(*ref_type);
        if self.references.len() == self.refs_indexed_len {
            return match self.refs_from.get(&(from, kind)) {
                Some(&i) => match self.references.get(i) {
                    Some(r) if r.from == from && r.ref_type == kind => &r.to,
                    _ => self.referenced_items_linear(from, kind),
                },
                None => &[],
            };
        }
        self.referenced_items_linear(from, kind)
    }

    fn referenced_items_linear(&self, from: ItemId, kind: FourCC) -> &[ItemId] {
        self.references
            .iter()
            .find(|r| r.from == from && r.ref_type == kind)
            .map_or(&[], |r| &r.to)
    }

    /// Items that reference `to` with the given reference type (e.g. `thmb` to find thumbnails of `to`).
    pub fn referencing_items(&self, to: ItemId, ref_type: &[u8; 4]) -> Vec<ItemId> {
        let kind = FourCC(*ref_type);
        if self.references.len() == self.refs_indexed_len {
            return self.refs_to.get(&(to, kind)).cloned().unwrap_or_default();
        }
        self.references
            .iter()
            .filter(|r| r.ref_type == kind && r.to.contains(&to))
            .map(|r| r.from)
            .collect()
    }

    /// Auxiliary images of an image (`auxl` references): items that refine it, such as an alpha
    /// plane, a depth map or a gain map.
    ///
    /// When a derived image has no auxiliary image of its own, those of its first input (e.g.
    /// the first tile of a grid) are returned, as the EXIF accessors do.
    pub fn auxiliary_items(&self, image: ItemId) -> Vec<ItemId> {
        let direct = self.referencing_items(image, b"auxl");
        if !direct.is_empty() {
            return direct;
        }
        self.referenced_items(image, b"dimg")
            .first()
            .map_or_else(Vec::new, |&first| self.referencing_items(first, b"auxl"))
    }

    /// Subtype bytes of an item's `auxC` property, if it has one.
    ///
    /// These bytes carry codec-specific auxiliary information. Depth maps use them for the
    /// HEVC depth representation information SEI message; an auxiliary image without an `auxC`
    /// property, or without subtype data, gives `None` or an empty slice.
    pub fn auxiliary_subtypes(&self, id: ItemId) -> Result<Option<&[u8]>, Error> {
        // Looked up here rather than copied per item at parse time: many items sharing one
        // large `auxC` would multiply its bytes.
        Ok(self.item(id)?.properties.iter().find_map(|association| {
            let index = usize::from(association.index).checked_sub(1)?;
            self.auxiliary_type_data.get(index)?.as_deref()
        }))
    }

    /// Item IDs of the top-level images, in declaration order: the images meant to be displayed,
    /// as opposed to their tiles, thumbnails and auxiliary planes.
    ///
    /// An item is a top-level image when its type is an image type ([`is_image_item`]), it is not
    /// hidden, it is not an input of a derived image (a `dimg` reference, e.g. a grid tile), and it
    /// is not a thumbnail (`thmb`) or an auxiliary image such as an alpha plane (`auxl`).
    ///
    /// Most files hold a single image, so the list has one entry. Bursts, "collections" and Apple
    /// dynamic HEIF hold several. [`HeifFile::primary_id`] is always listed, first when the scan
    /// above did not already include it first.
    pub fn top_level_image_ids(&self) -> Vec<ItemId> {
        let mut ids: Vec<ItemId> = displayed_images(&self.items, &self.references).collect();
        if !ids.contains(&self.primary_id) {
            ids.insert(0, self.primary_id);
        }
        ids
    }

    /// Raw item data, with all extents concatenated.
    ///
    /// With construction method 2 (`iloc` version 1 or 2), extents point into the data of the
    /// items the item references with `iloc` references, which may themselves be built that way.
    pub fn item_data(&self, id: ItemId) -> Result<Cow<'a, [u8]>, Error> {
        let mut budget = Budget {
            items: MAX_CONSTRUCTED_ITEMS,
            bytes: self.data.len().saturating_mul(2),
        };
        self.construct_item(id, 0, &mut budget)
    }

    /// Size of the file, in bytes.
    pub fn file_size(&self) -> u64 {
        self.data.len() as u64
    }

    /// Bytes that [`item_data`](Self::item_data) reads at most for an item, without reading them:
    /// its extents, and for an item made from others what building them copies. Extents past the
    /// end of the file, which cannot be read, count for nothing.
    pub fn stored_size(&self, id: ItemId) -> Result<u64, Error> {
        let location = self.item(id)?.location.as_ref();
        let own = location.map_or(0, |l| self.extents_size(&l.extents));
        Ok(own.saturating_add(self.copied.get(&id).copied().unwrap_or(0)))
    }

    fn extents_size(&self, extents: &[boxes::Extent]) -> u64 {
        let all = self.data.len() as u64;
        extents.iter().fold(0u64, |total, e| {
            let available = all.saturating_sub(e.offset);
            let length = match e.length {
                0 => available,
                length if length <= available => length,
                _ => 0,
            };
            total.saturating_add(length)
        })
    }

    fn construct_item(
        &self,
        id: ItemId,
        depth: u32,
        budget: &mut Budget,
    ) -> Result<Cow<'a, [u8]>, Error> {
        let item = self.item(id)?;
        let Some(loc) = &item.location else {
            return Ok(Cow::Borrowed(&[]));
        };
        let source = match loc.construction_method {
            ConstructionMethod::File => self.data,
            ConstructionMethod::Idat => self.idat.ok_or(Error::MissingBox(FourCC(*b"idat")))?,
            ConstructionMethod::Item => return self.construct_from_items(id, loc, depth, budget),
        };
        match loc.extents.as_slice() {
            [single] => Ok(Cow::Borrowed(extent_slice(source, single)?)),
            extents => {
                let parts = extents
                    .iter()
                    .map(|e| extent_slice(source, e))
                    .collect::<Result<Vec<_>, _>>()?;
                concat(&parts, source.len(), budget).map(Cow::Owned)
            }
        }
    }

    /// Construction method 2: each extent is a range of the data of one of the items that `id`
    /// references with `iloc` references (`extent_index`, 1-based).
    fn construct_from_items(
        &self,
        id: ItemId,
        loc: &ItemLocation,
        depth: u32,
        budget: &mut Budget,
    ) -> Result<Cow<'a, [u8]>, Error> {
        // Bounds reference cycles, and the work done for items referenced many times over.
        if depth >= MAX_CONSTRUCTION_DEPTH {
            return Err(invalid_iloc("item construction nested too deeply"));
        }
        budget.items = budget
            .items
            .checked_sub(1)
            .ok_or_else(|| invalid_iloc("too many items constructed from other items"))?;

        let refs = self.referenced_items(id, b"iloc");
        let source_index = |e: &boxes::Extent| -> Result<usize, Error> {
            usize::try_from(e.index.max(1) - 1)
                .ok()
                .filter(|&i| i < refs.len())
                .ok_or_else(|| invalid_iloc("extent_index without a matching `iloc` reference"))
        };
        // Each source item is constructed once, however many extents use it.
        let mut sources: Vec<Option<Cow<'a, [u8]>>> = vec![None; refs.len()];
        for e in &loc.extents {
            let i = source_index(e)?;
            if sources[i].is_none() {
                sources[i] = Some(self.construct_item(refs[i], depth + 1, budget)?);
            }
        }
        let source = |e: &boxes::Extent| -> Result<&[u8], Error> {
            Ok(sources[source_index(e)?].as_deref().unwrap_or_default())
        };

        if let [single] = loc.extents.as_slice()
            && let Some(Cow::Borrowed(data)) = sources[source_index(single)?]
        {
            return Ok(Cow::Borrowed(extent_slice(data, single)?));
        }
        let parts = loc
            .extents
            .iter()
            .map(|e| extent_slice(source(e)?, e))
            .collect::<Result<Vec<_>, _>>()?;
        concat(&parts, self.data.len(), budget).map(Cow::Owned)
    }

    /// Metadata items of type `item_type` describing `image` (`cdsc` references). When none
    /// describes `image` itself and it is a derived image, items describing its first input
    /// (e.g. the first tile of a grid) are used.
    fn metadata_items(&self, image: ItemId, accept: impl Fn(&Item) -> bool) -> Vec<ItemId> {
        let find = |id: ItemId| -> Vec<ItemId> {
            self.referencing_items(id, b"cdsc")
                .into_iter()
                .filter(|&m| {
                    self.item(m).is_ok_and(|item| {
                        let stored = item.location.as_ref();
                        accept(item) && stored.is_some_and(|l| !l.extents.is_empty())
                    })
                })
                .collect()
        };
        let direct = find(image);
        if !direct.is_empty() {
            return direct;
        }
        self.referenced_items(image, b"dimg")
            .first()
            .map_or_else(Vec::new, |&first| find(first))
    }

    /// EXIF metadata of an image, as TIFF data (starting with `II*\0` or `MM\0*`).
    ///
    /// Note: HEIF orientation is given by the `irot`/`imir` properties; an EXIF orientation tag,
    /// if present, is informative only and must not be applied on top of them.
    pub fn exif(&self, image: ItemId) -> Result<Option<Vec<u8>>, Error> {
        for id in self.metadata_items(image, |i| i.item_type.0 == *b"Exif") {
            let data = self.item_data(id)?;
            if let Some(tiff) = exif_tiff(&data) {
                return Ok(Some(tiff.to_vec()));
            }
        }
        Ok(None)
    }

    /// Region items (`rgan`) describing an image, through their `cdsc` reference.
    pub fn region_items(&self, image: ItemId) -> Vec<ItemId> {
        self.referencing_items(image, b"cdsc")
            .into_iter()
            .filter(|&id| self.item(id).is_ok_and(|i| i.item_type.0 == *b"rgan"))
            .collect()
    }

    /// Parses a region item, its referenced-mask regions linked to the targets of its `mask`
    /// references in order.
    pub fn region_item(&self, id: ItemId) -> Result<crate::region::RegionItem, Error> {
        if self.item(id)?.item_type.0 != *b"rgan" {
            return Err(Error::InvalidBox {
                box_type: FourCC(*b"rgan"),
                reason: "not a region item",
            });
        }
        let data = self.item_data(id)?;
        crate::region::RegionItem::parse(&data, self.referenced_items(id, b"mask"))
    }

    /// The `udes` user descriptions (name, description, tags) of an item, such as a region item.
    pub fn user_descriptions(
        &self,
        id: ItemId,
    ) -> Result<Vec<crate::region::UserDescription>, Error> {
        self.item_properties(id)?
            .filter_map(|p| match p {
                Property::Unknown(kind, content) if kind.0 == *b"udes" => Some(content),
                _ => None,
            })
            .map(|content| crate::region::UserDescription::parse(content))
            .collect()
    }

    /// IPTC metadata of an image: the IPTC-IIM block of an `iptc` item (or of a `mime` item of
    /// type `application/x-iptc`) that describes it, unparsed.
    pub fn iptc(&self, image: ItemId) -> Result<Option<Vec<u8>>, Error> {
        let accept = |i: &Item| {
            i.item_type.0 == *b"iptc"
                || (i.item_type.0 == *b"mime"
                    && i.content_type.as_deref() == Some("application/x-iptc"))
        };
        match self.metadata_items(image, accept).first() {
            Some(&id) => Ok(Some(self.item_data(id)?.into_owned())),
            None => Ok(None),
        }
    }

    /// XMP metadata of an image (an XML packet), from a `mime` item of type
    /// `application/rdf+xml`.
    pub fn xmp(&self, image: ItemId) -> Result<Option<Vec<u8>>, Error> {
        let accept = |i: &Item| {
            i.item_type.0 == *b"mime" && i.content_type.as_deref() == Some("application/rdf+xml")
        };
        match self.metadata_items(image, accept).first() {
            Some(&id) => Ok(Some(self.item_data(id)?.into_owned())),
            None => Ok(None),
        }
    }

    /// Walks `image` and its `dimg` sources (bounded against cycles) returning the first match.
    fn find_property<'b, T>(
        &'b self,
        image: ItemId,
        mut pick: impl FnMut(&'b Property) -> Option<T>,
    ) -> Result<Option<T>, Error> {
        let mut current = image;
        let mut visited = [0u32; MAX_CONSTRUCTION_DEPTH as usize];
        for depth in 0..visited.len() {
            for prop in self.item_properties(current)? {
                if let Some(found) = pick(prop) {
                    return Ok(Some(found));
                }
            }
            visited[depth] = current;
            let Some(&next) = self.referenced_items(current, b"dimg").first() else {
                return Ok(None);
            };
            if visited[..=depth].contains(&next) {
                return Ok(None);
            }
            current = next;
        }
        Ok(None)
    }

    /// Embedded ICC profile of an image (`colr` property of type `prof`/`rICC`). For a grid
    /// without its own profile, the profile of its first tile is returned. Profiles that are empty
    /// or not for the pixels are ignored: only uncompressed images can have others than RGB or gray
    /// ones, such as CMYK.
    pub fn icc_profile(&self, image: ItemId) -> Result<Option<&[u8]>, Error> {
        let uncompressed = self.find_property(image, |p| {
            matches!(p, Property::UncompressedConfig(_)).then_some(())
        })?;
        self.find_property(image, |p| match p {
            Property::Color(boxes::ColorInfo::Icc(icc))
                if is_image_profile(icc) || uncompressed.is_some() && !icc.is_empty() =>
            {
                Some(icc.as_slice())
            }
            _ => None,
        })
    }

    /// Content light level information (`clli` property) of an image, falling back to its first
    /// `dimg` source for derived images.
    pub fn content_light_level(
        &self,
        image: ItemId,
    ) -> Result<Option<boxes::ContentLightLevel>, Error> {
        self.find_property(image, |p| match p {
            Property::ContentLightLevel(clli) => Some(*clli),
            _ => None,
        })
    }

    /// Mastering display colour volume (`mdcv` property) of an image, falling back to its first
    /// `dimg` source for derived images.
    pub fn mastering_display_colour_volume(
        &self,
        image: ItemId,
    ) -> Result<Option<boxes::MasteringDisplayColourVolume>, Error> {
        self.find_property(image, |p| match p {
            Property::MasteringDisplayColourVolume(mdcv) => Some(*mdcv),
            _ => None,
        })
    }

    /// Grid description of a `grid` item.
    pub fn grid(&self, id: ItemId) -> Result<Grid, Error> {
        let item = self.item(id)?;
        if item.item_type.0 != *b"grid" {
            return Err(Error::InvalidBox {
                box_type: item.item_type,
                reason: "item is not a grid",
            });
        }
        Grid::parse(&self.item_data(id)?)
    }

    /// Writes a complete HEVC Annex B bitstream for an `hvc1` item into `out`, clearing any
    /// previous contents so callers decoding many tiles can reuse the buffer.
    pub fn hevc_bitstream_into(&self, id: ItemId, out: &mut Vec<u8>) -> Result<(), Error> {
        let config = self
            .hevc_config(id)?
            .ok_or(Error::MissingBox(FourCC(*b"hvcC")))?;
        let data = self.item_data(id)?;
        hevc_annex_b_into(config, &data, out)
    }

    /// Builds a complete HEVC Annex B bitstream for an `hvc1` item:
    /// the parameter sets from `hvcC` followed by the item's NAL units, each preceded by a
    /// `00 00 00 01` start code. This is what an HEVC decoder (or `ffmpeg`) expects.
    pub fn hevc_bitstream(&self, id: ItemId) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        self.hevc_bitstream_into(id, &mut out)?;
        Ok(out)
    }
}

/// Writes an Annex B HEVC stream into `out` (replacing its previous contents): the parameter sets
/// of `config`, then the length-prefixed NAL units of `data` (an item's data or a track sample),
/// each behind a start code.
pub fn hevc_annex_b_into(config: &HevcConfig, data: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
    out.clear();
    out.reserve(data.len() + 256);
    for nal in hevc_nal_units(config, data)? {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    Ok(())
}

/// The length-prefixed NAL units of an HEVC item payload or track sample, without the parameter
/// sets from `hvcC`.
pub fn hevc_sample_nal_units(nal_length_size: u8, data: &[u8]) -> Result<Vec<&[u8]>, Error> {
    let mut units = Vec::new();
    let len_size = usize::from(nal_length_size);
    let mut rest: &[u8] = data;
    while !rest.is_empty() {
        let (len_bytes, tail) = rest
            .split_at_checked(len_size)
            .ok_or(Error::UnexpectedEof)?;
        let len = len_bytes
            .iter()
            .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
        let (nal, tail) = tail.split_at_checked(len).ok_or(Error::UnexpectedEof)?;
        rest = tail;
        // A NAL unit has at least a 2-byte header (H.265 §7.3.1), so a zero length prefix is
        // malformed. It occurs in practice: the `hvc1` item of Nokia conformance file C034 is 4
        // bytes too long and overlaps the following Exif item, whose leading zero
        // exif_tiff_header_offset reads as such a prefix. Tolerate it like ffmpeg, which skips
        // NAL units of size 0, instead of emitting a bare start code the decoder cannot parse.
        if !nal.is_empty() {
            units.push(nal);
        }
    }
    Ok(units)
}

/// The NAL units of an HEVC picture, without copying them: the parameter sets of `config`, then
/// the length-prefixed ones of `data` (an item's data or a track sample).
pub fn hevc_nal_units<'n>(config: &'n HevcConfig, data: &'n [u8]) -> Result<Vec<&'n [u8]>, Error> {
    let mut units: Vec<&[u8]> = config.nal_units.iter().map(|nal| &nal[..]).collect();
    units.extend(hevc_sample_nal_units(config.nal_length_size, data)?);
    Ok(units)
}

/// An Annex B HEVC stream: the parameter sets of `config`, then the length-prefixed NAL units of
/// `data` (an item's data or a track sample), each behind a start code.
pub fn hevc_annex_b(config: &HevcConfig, data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    hevc_annex_b_into(config, data, &mut out)?;
    Ok(out)
}

/// Whether an ICC profile can describe the pixels of an image: it is not empty, nor for another
/// colour space than RGB or gray, such as the CMYK of a file made for printing. Data that are not
/// an ICC profile count as one, so that who applies them gets an error.
pub fn is_image_profile(icc: &[u8]) -> bool {
    let is_icc = icc.get(36..40) == Some(b"acsp");
    !icc.is_empty() && (!is_icc || matches!(&icc[16..20], b"RGB " | b"GRAY"))
}

/// The TIFF data (starting with `II*\0` or `MM\0*`) in the data of an `Exif` item, or `None` if it
/// has none.
pub fn exif_tiff(item_data: &[u8]) -> Option<&[u8]> {
    let is_tiff = |data: &[u8]| data.starts_with(b"II*\0") || data.starts_with(b"MM\0*");
    // In a `mini` box the TIFF data comes without the offset: no file is so large that these
    // bytes could be one.
    if is_tiff(item_data) {
        return Some(item_data);
    }
    // ExifDataBlock: exif_tiff_header_offset (u32), then the data.
    let (offset, data) = item_data.split_first_chunk()?;
    let find = |data| -> Option<&[u8]> {
        let tiff = <[u8]>::get(data, u32::from_be_bytes(*offset) as usize..)?;
        // Some writers keep the JPEG APP1 "Exif\0\0" prefix.
        let tiff = tiff.strip_prefix(b"Exif\0\0").unwrap_or(tiff);
        is_tiff(tiff).then_some(tiff)
    };
    // Xiaomi phones store a whole APP1 segment, then megabytes of their own data. The length of
    // the segment counts its own two bytes, but not the marker.
    let segment = match *data {
        [0xFF, 0xE1, high, low, ..] => data.get(..2 + usize::from(u16::from_be_bytes([high, low]))),
        _ => None,
    };
    segment.and_then(find).or_else(|| find(data))
}

/// Which of the `meta` boxes of a file describes its images, from their contents: the first with a
/// `pict` handler, or else the first.
pub(crate) fn image_meta(metas: &[&[u8]]) -> Option<usize> {
    let is_pict = |meta: &&[u8]| {
        let boxes = BoxIter::new(meta.get(4..).unwrap_or_default());
        let mut boxes = boxes.map_while(Result::ok);
        boxes
            .find(|b| b.header.box_type.0 == *b"hdlr")
            .and_then(|b| boxes::parse_handler(b.content).ok())
            .is_some_and(|handler| handler.0 == *b"pict")
    };
    let pict = metas.iter().position(is_pict);
    pict.or((!metas.is_empty()).then_some(0))
}

/// The images meant to be displayed, see [`HeifFile::top_level_image_ids`].
fn displayed_images(items: &[Item], references: &[ItemReference]) -> impl Iterator<Item = ItemId> {
    // Sets: a search of the references for each item would be quadratic.
    let mut not_displayed = HashSet::new();
    for r in references {
        match &r.ref_type.0 {
            b"dimg" => not_displayed.extend(&r.to),
            b"thmb" | b"auxl" => not_displayed.extend([r.from]),
            _ => {}
        }
    }
    items
        .iter()
        .filter(move |i| !i.hidden && is_image_item(i.item_type) && !not_displayed.contains(&i.id))
        .map(|i| i.id)
}

/// The location of an item, without the empty extents of metadata: Apple gives them a length of 0,
/// which otherwise means "to the end of the file".
fn without_empty_metadata(mut location: ItemLocation, item_type: FourCC) -> ItemLocation {
    if location.construction_method == ConstructionMethod::File
        && matches!(&item_type.0, b"Exif" | b"mime" | b"iptc")
    {
        location.extents.retain(|e| e.length != 0);
    }
    location
}

fn index_items(items: &[Item]) -> HashMap<ItemId, usize> {
    items
        .iter()
        .enumerate()
        .map(|(i, item)| (item.id, i))
        .collect()
}

type RefIndex = (
    HashMap<(ItemId, FourCC), usize>,
    HashMap<(ItemId, FourCC), Vec<ItemId>>,
);

fn index_references(references: &[ItemReference]) -> RefIndex {
    let mut from_map = HashMap::with_capacity(references.len());
    let mut to_map: HashMap<(ItemId, FourCC), Vec<ItemId>> = HashMap::new();
    for (i, r) in references.iter().enumerate() {
        from_map.entry((r.from, r.ref_type)).or_insert(i);
        match r.to.as_slice() {
            [] => {}
            [only] => {
                to_map.entry((*only, r.ref_type)).or_default().push(r.from);
            }
            many => {
                let mut seen = HashSet::with_capacity(many.len());
                for &target in many {
                    if seen.insert(target) {
                        to_map.entry((target, r.ref_type)).or_default().push(r.from);
                    }
                }
            }
        }
    }
    (from_map, to_map)
}

/// Whether an item type is an image, coded or derived, as opposed to metadata (`Exif`, `mime`)
/// or another kind of helper.
///
/// Covers the standard image item types a HEIF file may hold: `hvc1`/`hev1` (HEVC), `avc1` (AVC),
/// `av01` (AV1), `jpeg`, `unci` (uncompressed), and the derived `grid`, `iovl` and `iden`.
pub fn is_image_item(item_type: FourCC) -> bool {
    let t = &item_type.0;
    t == b"hvc1"
        || t == b"hev1"
        || t == b"avc1"
        || t == b"av01"
        || t == b"jpeg"
        || t == b"unci"
        || t == b"grid"
        || t == b"iovl"
        || t == b"iden"
}

/// Maximum nesting of items constructed from other items (construction method 2).
const MAX_CONSTRUCTION_DEPTH: u32 = 8;
/// Maximum number of items constructed from other items for one [`HeifFile::item_data`] call.
const MAX_CONSTRUCTED_ITEMS: u32 = 256;

/// Limits on the work done by one [`HeifFile::item_data`] call.
struct Budget {
    /// Items that may still be constructed from other items.
    items: u32,
    /// Bytes that may still be copied.
    bytes: usize,
}

fn invalid_iloc(reason: &'static str) -> Error {
    Error::InvalidBox {
        box_type: FourCC(*b"iloc"),
        reason,
    }
}

/// The bytes of `source` covered by an extent.
fn extent_slice<'s>(source: &'s [u8], e: &boxes::Extent) -> Result<&'s [u8], Error> {
    let start = usize::try_from(e.offset).map_err(|_| Error::UnexpectedEof)?;
    let end = if e.length == 0 {
        source.len()
    } else {
        usize::try_from(e.length)
            .ok()
            .and_then(|l| start.checked_add(l))
            .ok_or(Error::UnexpectedEof)?
    };
    source.get(start..end).ok_or(Error::UnexpectedEof)
}

/// Concatenates extents. The result cannot be larger than `limit` (the size of their source),
/// so that overlapping extents cannot make a small file expand to gigabytes.
fn concat(parts: &[&[u8]], limit: usize, budget: &mut Budget) -> Result<Vec<u8>, Error> {
    let total = parts
        .iter()
        .try_fold(0usize, |acc, p| acc.checked_add(p.len()))
        .filter(|&total| total <= limit && total <= budget.bytes)
        .ok_or_else(|| invalid_iloc("item data larger than its source"))?;
    budget.bytes -= total;
    Ok(parts.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> HevcConfig {
        HevcConfig {
            profile_idc: 1,
            level_idc: 93,
            chroma_format: 1,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            nal_length_size: 4,
            nal_units: vec![vec![0x40, 0x01, 0xAA]],
        }
    }

    #[test]
    fn annex_b_skips_zero_length_nal_units() {
        // A slice NAL unit, then a zero length prefix as in Nokia's C034.heic.
        let data = [0, 0, 0, 3, 0x26, 0x01, 0xBB, 0, 0, 0, 0];
        assert_eq!(
            hevc_annex_b(&config(), &data).unwrap(),
            [0, 0, 0, 1, 0x40, 0x01, 0xAA, 0, 0, 0, 1, 0x26, 0x01, 0xBB]
        );
    }

    #[test]
    fn annex_b_rejects_truncated_nal_units() {
        assert!(hevc_annex_b(&config(), &[0, 0, 0, 5, 0x26, 0x01]).is_err());
        assert!(hevc_annex_b(&config(), &[0, 0]).is_err());
    }

    #[test]
    fn exif_items_hold_tiff_data_in_several_ways() {
        let tiff = b"MM\0*\0\0\0\x08\0\0";
        let get = |item: &[u8]| exif_tiff(item).map(<[u8]>::to_vec);
        let whole = Some(tiff.to_vec());
        assert_eq!(get(tiff), whole);
        assert_eq!(get(&[b"\0\0\0\0", &tiff[..]].concat()), whole);
        assert_eq!(get(&[b"\0\0\0\x06Exif\0\0", &tiff[..]].concat()), whole);
        assert_eq!(get(&[b"\0\0\0\0Exif\0\0", &tiff[..]].concat()), whole);
        // A JPEG segment of 18 bytes, then other data.
        let segment = |len: u8| {
            let header = [0, 0, 0, 10, 0xFF, 0xE1, 0, len];
            [&header, &b"Exif\0\0"[..], tiff, b"vendor"].concat()
        };
        assert_eq!(get(&segment(18)), whole);
        // A wrong length.
        let rest = Some([&tiff[..], b"vendor"].concat());
        assert_eq!(get(&segment(200)), rest);
        assert_eq!(get(&segment(3)), rest);
        assert_eq!(get(b"\0\0\0\0vendor"), None);
        assert_eq!(get(b"\xFF\xFF\xFF\xFF\xFF\xE1\0"), None);
        assert_eq!(get(b"\0\0"), None);
    }

    #[test]
    fn the_first_meta_with_a_pict_handler_describes_the_images() {
        let meta = |handler: &[u8; 4]| {
            let mut meta = b"\0\0\0\0\0\0\0\x21hdlr\0\0\0\0\0\0\0\0".to_vec();
            meta.extend_from_slice(handler);
            meta.extend_from_slice(&[0; 13]);
            meta
        };
        let (mdta, pict) = (meta(b"mdta"), meta(b"pict"));
        assert_eq!(image_meta(&[&mdta, &pict, &pict]), Some(1));
        assert_eq!(image_meta(&[&mdta, &mdta]), Some(0));
        assert_eq!(image_meta(&[&[], &pict]), Some(1));
        assert_eq!(image_meta(&[]), None);
    }

    #[test]
    fn icc_profile_breaks_dimg_cycles() {
        let item = |id: ItemId| Item {
            id,
            item_type: FourCC(*b"grid"),
            name: String::new(),
            hidden: false,
            content_type: None,
            properties: Vec::new(),
            location: None,
        };
        let file = HeifFile {
            data: &[],
            file_type: FileType {
                major_brand: FourCC(*b"heic"),
                minor_version: 0,
                compatible_brands: Vec::new(),
            },
            primary_id: 1,
            items: vec![item(1), item(2)],
            properties: Vec::new(),
            references: vec![
                ItemReference {
                    ref_type: FourCC(*b"dimg"),
                    from: 1,
                    to: vec![2],
                },
                ItemReference {
                    ref_type: FourCC(*b"dimg"),
                    from: 2,
                    to: vec![1],
                },
            ],
            idat: None,
            auxiliary_type_data: Vec::new(),
            malformed: BTreeMap::new(),
            index: HashMap::new(),
            refs_from: HashMap::new(),
            refs_to: HashMap::new(),
            refs_indexed_len: 0,
            copied: HashMap::new(),
        };
        assert_eq!(file.icc_profile(1).unwrap(), None);
    }

    #[test]
    fn reference_index_matches_linear_lookup_including_duplicates() {
        let refs = vec![
            ItemReference {
                ref_type: FourCC(*b"dimg"),
                from: 10,
                to: vec![1, 2, 1, 3],
            },
            ItemReference {
                ref_type: FourCC(*b"dimg"),
                from: 10,
                to: vec![4],
            },
            ItemReference {
                ref_type: FourCC(*b"auxl"),
                from: 20,
                to: vec![10],
            },
            ItemReference {
                ref_type: FourCC(*b"auxl"),
                from: 21,
                to: vec![10, 10],
            },
        ];
        let (refs_from, refs_to) = index_references(&refs);
        let indexed = HeifFile {
            data: &[],
            file_type: FileType {
                major_brand: FourCC(*b"heic"),
                minor_version: 0,
                compatible_brands: Vec::new(),
            },
            primary_id: 10,
            items: Vec::new(),
            properties: Vec::new(),
            references: refs.clone(),
            idat: None,
            auxiliary_type_data: Vec::new(),
            malformed: BTreeMap::new(),
            index: HashMap::new(),
            refs_from,
            refs_to,
            refs_indexed_len: refs.len(),
            copied: HashMap::new(),
        };
        let linear = HeifFile {
            refs_from: HashMap::new(),
            refs_to: HashMap::new(),
            refs_indexed_len: 0,
            ..indexed.clone()
        };
        for id in [1, 2, 3, 4, 10, 20, 21, 99] {
            for kind in [b"dimg", b"auxl", b"thmb"] {
                assert_eq!(
                    indexed.referenced_items(id, kind),
                    linear.referenced_items(id, kind)
                );
                assert_eq!(
                    indexed.referencing_items(id, kind),
                    linear.referencing_items(id, kind)
                );
            }
        }
    }

    fn box_bytes(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
        let mut out = (content.len() as u32 + 8).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(content);
        out
    }

    fn full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut content = Vec::with_capacity(4 + body.len());
        content.push(version);
        content.extend_from_slice(&flags.to_be_bytes()[1..]);
        content.extend_from_slice(body);
        box_bytes(kind, &content)
    }

    fn minimal_heif(handler: &[u8; 4], item_type: &[u8; 4]) -> Vec<u8> {
        let ftyp = box_bytes(b"ftyp", b"heic\0\0\0\0heic");
        let mut hdlr_body = vec![0; 4];
        hdlr_body.extend_from_slice(handler);
        hdlr_body.extend_from_slice(&[0; 13]);
        let hdlr = full_box(b"hdlr", 0, 0, &hdlr_body);
        let pitm = full_box(b"pitm", 0, 0, &1u16.to_be_bytes());
        let mut infe_body = Vec::new();
        infe_body.extend_from_slice(&1u16.to_be_bytes());
        infe_body.extend_from_slice(&0u16.to_be_bytes());
        infe_body.extend_from_slice(item_type);
        infe_body.push(0);
        let infe = full_box(b"infe", 2, 0, &infe_body);
        let mut iinf_body = 1u16.to_be_bytes().to_vec();
        iinf_body.extend_from_slice(&infe);
        let iinf = full_box(b"iinf", 0, 0, &iinf_body);
        let mut meta_body = hdlr;
        meta_body.extend_from_slice(&pitm);
        meta_body.extend_from_slice(&iinf);
        let meta = full_box(b"meta", 0, 0, &meta_body);
        [ftyp, meta].concat()
    }

    #[test]
    fn parse_checks_handler_only_for_non_image_primary() {
        let bad = minimal_heif(b"mdta", b"mine");
        assert!(matches!(
            HeifFile::parse(&bad),
            Err(Error::InvalidBox { box_type, .. }) if box_type == FourCC(*b"hdlr")
        ));
        let ok = minimal_heif(b"mdta", b"hvc1");
        assert_eq!(HeifFile::parse(&ok).unwrap().primary_id, 1);
    }

    fn make_profile(space: &[u8; 4]) -> Vec<u8> {
        let mut icc = vec![0u8; 40];
        icc[16..20].copy_from_slice(space);
        icc[36..40].copy_from_slice(b"acsp");
        icc
    }

    fn empty_file(data: &[u8]) -> HeifFile<'_> {
        HeifFile {
            data,
            file_type: FileType {
                major_brand: FourCC(*b"heic"),
                minor_version: 0,
                compatible_brands: Vec::new(),
            },
            primary_id: 1,
            items: Vec::new(),
            properties: Vec::new(),
            references: Vec::new(),
            idat: None,
            auxiliary_type_data: Vec::new(),
            malformed: BTreeMap::new(),
            index: HashMap::new(),
            refs_from: HashMap::new(),
            refs_to: HashMap::new(),
            refs_indexed_len: 0,
            copied: HashMap::new(),
        }
    }

    #[test]
    fn copied_bytes_stored_size_and_extents_size_track_nested_items() {
        let payload = [0xABu8; 64];
        let mut file = empty_file(&payload);
        let item = |id: ItemId, loc: ItemLocation| Item {
            id,
            item_type: FourCC(*b"hvc1"),
            name: String::new(),
            hidden: false,
            content_type: None,
            properties: Vec::new(),
            location: Some(loc),
        };
        let ext = |index: u64, offset: u64, length: u64| boxes::Extent {
            index,
            offset,
            length,
        };
        // Item 1 has two extents (10 + 20 = 30 bytes) so using it as a source copies 30 bytes.
        file.items = vec![
            item(
                1,
                ItemLocation {
                    id: 1,
                    construction_method: ConstructionMethod::File,
                    extents: vec![ext(0, 0, 10), ext(0, 10, 20)],
                },
            ),
            item(
                2,
                ItemLocation {
                    id: 2,
                    construction_method: ConstructionMethod::Item,
                    extents: vec![ext(1, 0, 12), ext(1, 12, 8)],
                },
            ),
            item(
                3,
                ItemLocation {
                    id: 3,
                    construction_method: ConstructionMethod::Item,
                    extents: vec![ext(1, 0, 5)],
                },
            ),
        ];
        file.references = vec![
            ItemReference {
                ref_type: FourCC(*b"iloc"),
                from: 2,
                to: vec![1],
            },
            ItemReference {
                ref_type: FourCC(*b"iloc"),
                from: 3,
                to: vec![2],
            },
        ];
        file.index = index_items(&file.items);
        let (refs_from, refs_to) = index_references(&file.references);
        file.refs_from = refs_from;
        file.refs_to = refs_to;
        file.refs_indexed_len = file.references.len();
        file.copied = file.copied_bytes();

        assert_eq!(file.file_size(), 64);
        assert_eq!(file.stored_size(1).unwrap(), 30);
        assert_eq!(file.stored_size(2).unwrap(), 20 + 30);
        assert_eq!(file.stored_size(3).unwrap(), 5 + (20 + 30));

        assert_eq!(file.extents_size(&[ext(0, 10, 0)]), 54);
        assert_eq!(file.extents_size(&[ext(0, 60, 10)]), 0);
        assert_eq!(file.extents_size(&[ext(0, 60, 4)]), 4);
    }

    #[test]
    fn construct_from_items_enforces_max_depth() {
        let payload = [1u8; 8];
        let mut file = empty_file(&payload);
        let ext = |index: u64, offset: u64, length: u64| boxes::Extent {
            index,
            offset,
            length,
        };
        file.items.push(Item {
            id: 1,
            item_type: FourCC(*b"hvc1"),
            name: String::new(),
            hidden: false,
            content_type: None,
            properties: Vec::new(),
            location: Some(ItemLocation {
                id: 1,
                construction_method: ConstructionMethod::File,
                extents: vec![ext(0, 0, 4)],
            }),
        });
        // Chain of MAX_CONSTRUCTION_DEPTH + 1 constructed items (depth 0..=8) exceeds limit.
        for id in 2..=(MAX_CONSTRUCTION_DEPTH + 2) {
            file.items.push(Item {
                id,
                item_type: FourCC(*b"hvc1"),
                name: String::new(),
                hidden: false,
                content_type: None,
                properties: Vec::new(),
                location: Some(ItemLocation {
                    id,
                    construction_method: ConstructionMethod::Item,
                    extents: vec![ext(1, 0, 4)],
                }),
            });
            file.references.push(ItemReference {
                ref_type: FourCC(*b"iloc"),
                from: id,
                to: vec![id - 1],
            });
        }
        file.index = index_items(&file.items);
        let (refs_from, refs_to) = index_references(&file.references);
        file.refs_from = refs_from;
        file.refs_to = refs_to;
        file.refs_indexed_len = file.references.len();

        let err = file.item_data(MAX_CONSTRUCTION_DEPTH + 2).unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidBox { box_type, .. } if box_type == FourCC(*b"iloc")
        ));
    }

    #[test]
    fn concat_enforces_and_decrements_budget() {
        let mut budget = Budget {
            items: 4,
            bytes: 10,
        };
        let first = concat(&[b"abcd", b"ef"], 100, &mut budget).unwrap();
        assert_eq!(first, b"abcdef");
        assert_eq!(budget.bytes, 4);
        assert!(concat(&[b"12345"], 100, &mut budget).is_err());
        let exact = concat(&[b"1234"], 100, &mut budget).unwrap();
        assert_eq!(exact, b"1234");
        assert_eq!(budget.bytes, 0);
        assert!(concat(&[b"x"], 100, &mut budget).is_err());
    }

    #[test]
    fn icc_profile_filters_cmyk_except_for_uncompressed_and_accessors_work() {
        let rgb = make_profile(b"RGB ");
        let gray = make_profile(b"GRAY");
        let cmyk = make_profile(b"CMYK");
        assert!(is_image_profile(&rgb));
        assert!(is_image_profile(&gray));
        assert!(!is_image_profile(&cmyk));
        assert!(!is_image_profile(&[]));
        assert!(is_image_profile(b"not-icc"));

        let uncc = UncompressedConfig {
            version: 1,
            profile: u32::from_be_bytes(*b"rgb3"),
            components: Vec::new(),
            sampling: 0,
            interleave: 1,
            block_size: 0,
            components_little_endian: false,
            block_pad_lsb: false,
            block_little_endian: false,
            block_reversed: false,
            pad_unknown: false,
            pixel_size: 0,
            row_align_size: 0,
            tile_align_size: 0,
            columns: 1,
            rows: 1,
        };
        let cmpd = ComponentDescriptions {
            components: vec![boxes::ComponentDescription {
                component_type: 4,
                uri: None,
            }],
        };
        let clli = boxes::ContentLightLevel::new(800, 300);
        let mdcv =
            boxes::MasteringDisplayColourVolume::new([(1, 2), (3, 4), (5, 6)], (7, 8), 1000, 10);
        let mut file = empty_file(&[]);
        file.properties = vec![
            Property::Color(boxes::ColorInfo::Icc(cmyk.clone())),
            Property::Color(boxes::ColorInfo::Icc(Vec::new())),
            Property::UncompressedConfig(uncc.clone()),
            Property::ComponentDescriptions(cmpd.clone()),
            Property::ContentLightLevel(clli),
            Property::MasteringDisplayColourVolume(mdcv),
            Property::AuxiliaryType("urn:test".into()),
        ];
        file.auxiliary_type_data = vec![None, None, None, None, None, None, Some(vec![7, 8])];
        let assoc = |index: u16| PropertyAssociation {
            index,
            essential: false,
        };
        file.items = vec![
            Item {
                id: 1,
                item_type: FourCC(*b"hvc1"),
                name: String::new(),
                hidden: false,
                content_type: None,
                properties: vec![assoc(1), assoc(5), assoc(6), assoc(7)],
                location: None,
            },
            Item {
                id: 2,
                item_type: FourCC(*b"unci"),
                name: String::new(),
                hidden: false,
                content_type: None,
                properties: vec![assoc(2), assoc(1), assoc(3), assoc(4)],
                location: None,
            },
            Item {
                id: 3,
                item_type: FourCC(*b"unci"),
                name: String::new(),
                hidden: false,
                content_type: None,
                properties: vec![assoc(2), assoc(3)],
                location: None,
            },
        ];
        file.index = index_items(&file.items);

        assert_eq!(file.icc_profile(1).unwrap(), None);
        assert_eq!(file.icc_profile(2).unwrap(), Some(cmyk.as_slice()));
        assert_eq!(file.icc_profile(3).unwrap(), None);
        assert_eq!(file.uncompressed_config(2).unwrap(), Some(&uncc));
        assert_eq!(file.uncompressed_config(1).unwrap(), None);
        assert_eq!(file.component_descriptions(2).unwrap(), Some(cmpd));
        assert_eq!(file.component_descriptions(1).unwrap(), None);
        assert_eq!(file.content_light_level(1).unwrap(), Some(clli));
        assert_eq!(file.mastering_display_colour_volume(1).unwrap(), Some(mdcv));
        assert_eq!(file.auxiliary_subtypes(1).unwrap(), Some(&[7, 8][..]));
        assert_eq!(file.auxiliary_subtypes(2).unwrap(), None);
        assert!(file.item_properties(99).is_err());
        assert!(file.item(99).is_err());
    }
}
