//! HEVC decoder glue for HEIF items and image sequences.
//!
//! When the `heic` feature is disabled, every entry point returns [`Error::Unsupported`] naming
//! `heic` (or `None`/`Ok(None)` for optional metadata lookups) without duplicating the picture
//! types, which live in [`crate::picture`].

use heifer_isobmff::{HeifFile, ItemId};

use crate::Error;

pub(crate) type SpsInfo = (u32, u32, u8, u16);

#[cfg(feature = "heic")]
mod inner {
    use std::collections::HashMap;
    use std::sync::OnceLock;

    use heifer_hevc_dec::decoder::{self as hevc_dec, CropWindow as HevcCrop, DecodedFrameView};
    use heifer_hevc_dec::nal::split_annex_b;
    use heifer_hevc_dec::params::{ParameterSets, Sps};
    use heifer_hevc_dec::{AlphaChannelInfo, Error as HevcError, LayerFrame};
    use heifer_isobmff::boxes::{HevcConfig, Property};
    use heifer_isobmff::track::Track;
    use heifer_isobmff::{FourCC, HeifFile, ItemId, hevc_nal_units, hevc_sample_nal_units};

    use crate::format::Eye;
    use crate::heif::MAX_DEPTH;
    use crate::heif::sequence::{Layers, Pictures};
    use crate::picture::{CropWindow, Frame, NativeFrame, PictureView, SamplePlanes};
    use crate::{DecodeControl, Error};

    pub(crate) use heifer_hevc_dec::decoder::{DecodeOptions, DecodeWorkspace};
    pub(crate) use heifer_hevc_dec::nal::unescape_rbsp;

    /// Converts an HEVC decoder crop window to `heifer`'s internal representation.
    fn crop_of(crop: HevcCrop) -> CropWindow {
        CropWindow {
            x: crop.x,
            y: crop.y,
            widths: crop.widths,
            heights: crop.heights,
        }
    }

    /// Borrows an HEVC decoded frame view without copying any pixel data.
    pub(crate) fn view_of(view: DecodedFrameView<'_>) -> PictureView<'_> {
        match view {
            DecodedFrameView::U8(f, crop) => PictureView {
                planes: SamplePlanes::U8([&f.planes[0], &f.planes[1], &f.planes[2]]),
                widths: f.widths,
                crop: crop_of(crop),
                bit_depth: f.bit_depth,
                chroma_format: f.chroma_format,
                full_range: f.full_range,
                matrix_coeffs: f.matrix_coeffs,
            },
            DecodedFrameView::U16(f, crop) => PictureView {
                planes: SamplePlanes::U16([&f.planes[0], &f.planes[1], &f.planes[2]]),
                widths: f.widths,
                crop: crop_of(crop),
                bit_depth: f.bit_depth,
                chroma_format: f.chroma_format,
                full_range: f.full_range,
                matrix_coeffs: f.matrix_coeffs,
            },
        }
    }

    /// Converts an owned HEVC frame into `heifer`'s internal `Frame`.
    fn frame_of(frame: hevc_dec::Frame) -> Frame {
        Frame {
            widths: frame.widths,
            heights: frame.heights,
            planes: frame.planes,
            bit_depth: frame.bit_depth,
            chroma_format: frame.chroma_format,
            full_range: frame.full_range,
            matrix_coeffs: frame.matrix_coeffs,
        }
    }

    /// Row callback receiving zero-copy `PictureView` bands.
    pub(crate) type TakeRows<'t> = dyn FnMut(&PictureView<'_>, u32) -> bool + Send + Sync + 't;

    /// A picture lent by the HEVC sequence decoder.
    pub(crate) struct SequencePicture(heifer_hevc_dec::SequencePicture);

    impl SequencePicture {
        pub(crate) fn view(&self) -> PictureView<'_> {
            view_of(self.0.view())
        }

        pub(crate) fn view_at(&self, row: u32) -> (PictureView<'_>, u32, u32) {
            let (view, first, end) = self.0.view_at(row);
            (view_of(view), first, end)
        }

        pub(crate) fn coded_size(&self) -> (u32, u32) {
            self.0.coded_size()
        }
    }

    /// Stateful HEVC sequence decoder.
    pub(crate) struct SequenceDecoder(heifer_hevc_dec::SequenceDecoder);

    impl SequenceDecoder {
        pub(crate) fn new(options: DecodeOptions) -> Self {
            Self(heifer_hevc_dec::SequenceDecoder::new(options))
        }

        pub(crate) fn set_cancel(&mut self, flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {
            self.0.set_cancel(flag);
        }

        pub(crate) fn add_parameter_sets(&mut self, stream: &[u8]) -> Result<(), HevcError> {
            self.0.add_parameter_sets(stream)
        }

        pub(crate) fn decode_ahead(&mut self, stream: &[u8]) -> bool {
            self.0.decode_ahead(stream)
        }

        pub(crate) fn pictures_ahead(&self) -> usize {
            self.0.pictures_ahead()
        }
    }

    /// Maximum number of full `ParameterSets` (~22 KiB each) retained in [`ConfigCache`] so
    /// files with tens of thousands of distinct `hvcC` boxes stay bounded in memory (~1.4 MiB max).
    const MAX_CACHED_HVCC_SETS: usize = 64;

    /// Compact SPS metadata extracted once from an `hvcC` property (~24 bytes).
    #[derive(Clone, Copy)]
    pub(crate) struct HevcMeta {
        pub(crate) sps_pixels: Option<u64>,
        pub(crate) sps_info: Option<(u32, u32, u8, u16)>,
        pub(crate) vui_colour: Option<(u16, u16)>,
    }

    /// Cached `hvcC` metadata and (for up to [`MAX_CACHED_HVCC_SETS`] highest-impact shared entries
    /// during decode) parsed `ParameterSets` for one `ipco` property.
    struct CachedHevcConfig {
        meta: HevcMeta,
        sets: Option<Box<ParameterSets>>,
    }

    enum CachedEntry {
        Parsed(CachedHevcConfig),
        Failed(HevcError),
    }

    struct CacheSlot {
        allow_sets: bool,
        entry: OnceLock<CachedEntry>,
    }

    enum CacheLookup<'s, 'f> {
        Uncached,
        Hit(&'f HevcConfig, &'s CachedHevcConfig),
        Failed(HevcError),
    }

    impl HevcMeta {
        fn from_sets(sets: &ParameterSets) -> Self {
            let sps_pixels = sets
                .sps
                .iter()
                .flatten()
                .map(|sps| {
                    u64::from(sps.pic_width_in_luma_samples)
                        * u64::from(sps.pic_height_in_luma_samples)
                })
                .max();
            let sps_info = sps_info_from_sets(sets);
            let vui_colour = sps_colour(sets);
            Self {
                sps_pixels,
                sps_info,
                vui_colour,
            }
        }
    }

    fn hvcc_payload_bytes(config: &HevcConfig) -> u64 {
        config
            .nal_units
            .iter()
            .fold(0u64, |acc, nal| acc.saturating_add(nal.len() as u64))
    }

    /// Lazily caches parsed `hvcC` parameter sets and SPS metadata per shared `ipco` property index.
    pub(crate) struct ConfigCache {
        slots: HashMap<usize, CacheSlot>,
        meta_only: bool,
    }

    impl ConfigCache {
        pub(crate) fn with_mode(file: &HeifFile<'_>, meta_only: bool) -> Self {
            let total_hvcc = file
                .properties
                .iter()
                .filter(|p| matches!(p, Property::HevcConfig(_)))
                .count();
            let mut slots = HashMap::new();
            if total_hvcc > 0 {
                if total_hvcc <= MAX_CACHED_HVCC_SETS {
                    for (idx, prop) in file.properties.iter().enumerate() {
                        if matches!(prop, Property::HevcConfig(_)) {
                            slots.insert(
                                idx,
                                CacheSlot {
                                    allow_sets: !meta_only,
                                    entry: OnceLock::new(),
                                },
                            );
                        }
                    }
                } else {
                    let mut item_uses: HashMap<ItemId, u64> = HashMap::new();
                    for r in file.references.iter().filter(|r| r.ref_type.0 == *b"dimg") {
                        for &to in &r.to {
                            let e = item_uses.entry(to).or_insert(0);
                            *e = e.saturating_add(1);
                        }
                    }
                    let propagate_dimg = |uses: &mut HashMap<ItemId, u64>| {
                        for _ in 0..MAX_DEPTH {
                            let mut changed = false;
                            for r in file.references.iter().filter(|r| r.ref_type.0 == *b"dimg") {
                                let parent = uses.get(&r.from).copied().unwrap_or(0);
                                if parent <= 1 {
                                    continue;
                                }
                                let mut per_child: HashMap<ItemId, u64> = HashMap::new();
                                for &to in &r.to {
                                    let e = per_child.entry(to).or_insert(0);
                                    *e = e.saturating_add(1);
                                }
                                for (to, mult) in per_child {
                                    let needed = parent.saturating_mul(mult);
                                    let entry = uses.entry(to).or_insert(0);
                                    if needed > *entry {
                                        *entry = needed;
                                        changed = true;
                                    }
                                }
                            }
                            if !changed {
                                break;
                            }
                        }
                    };
                    propagate_dimg(&mut item_uses);
                    for r in file.references.iter().filter(|r| r.ref_type.0 == *b"auxl") {
                        let mut total = 0u64;
                        for &to in &r.to {
                            total = total.saturating_add(item_uses.get(&to).copied().unwrap_or(1));
                        }
                        if total >= 2 {
                            let entry = item_uses.entry(r.from).or_insert(0);
                            if total > *entry {
                                *entry = total;
                            }
                        }
                    }
                    for r in file.references.iter().filter(|r| r.ref_type.0 == *b"pred") {
                        let parent = item_uses.get(&r.from).copied().unwrap_or(1);
                        if parent >= 2 {
                            for &to in &r.to {
                                let entry = item_uses.entry(to).or_insert(0);
                                if parent > *entry {
                                    *entry = parent;
                                }
                            }
                        }
                    }
                    propagate_dimg(&mut item_uses);

                    let mut counts: HashMap<usize, u64> = HashMap::new();
                    for item in &file.items {
                        let uses = item_uses.get(&item.id).copied().unwrap_or(1).max(1);
                        for assoc in &item.properties {
                            if let Some(idx) = usize::from(assoc.index).checked_sub(1)
                                && matches!(file.properties.get(idx), Some(Property::HevcConfig(_)))
                            {
                                let count = counts.entry(idx).or_insert(0);
                                *count = count.saturating_add(uses);
                            }
                        }
                    }
                    let mut ranked: Vec<(u64, usize)> = counts
                        .into_iter()
                        .filter(|&(_, count)| count >= 2)
                        .map(|(idx, count)| {
                            let bytes = match file.properties.get(idx) {
                                Some(Property::HevcConfig(cfg)) => hvcc_payload_bytes(cfg).max(1),
                                _ => 1,
                            };
                            (count.saturating_mul(bytes), idx)
                        })
                        .collect();
                    ranked.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    for (rank, (_, idx)) in ranked.into_iter().enumerate() {
                        slots.insert(
                            idx,
                            CacheSlot {
                                allow_sets: !meta_only && rank < MAX_CACHED_HVCC_SETS,
                                entry: OnceLock::new(),
                            },
                        );
                    }
                }
            }
            Self { slots, meta_only }
        }

        /// Bytes of `hvcC` payload for `id` that are not cached for the current operation.
        pub(crate) fn uncached_hvcc_bytes(
            &self,
            file: &HeifFile<'_>,
            id: ItemId,
        ) -> Result<u64, Error> {
            let Some((idx, config)) = hevc_config_indexed(file, id)? else {
                return Ok(0);
            };
            let cached = match self.slots.get(&idx) {
                Some(_) if self.meta_only => true,
                Some(slot) => slot.allow_sets,
                None => false,
            };
            Ok(if cached {
                0
            } else {
                hvcc_payload_bytes(config)
            })
        }

        fn get_with_config<'s, 'f>(
            &'s self,
            file: &'f HeifFile<'_>,
            id: ItemId,
            control: Option<&DecodeControl>,
        ) -> Result<CacheLookup<'s, 'f>, Error> {
            let Some((idx, config)) = hevc_config_indexed(file, id)? else {
                return Ok(CacheLookup::Uncached);
            };
            let Some(slot) = self.slots.get(&idx) else {
                return Ok(CacheLookup::Uncached);
            };
            if let Some(entry) = slot.entry.get() {
                return Ok(match entry {
                    CachedEntry::Parsed(c) => CacheLookup::Hit(config, c),
                    CachedEntry::Failed(e) => CacheLookup::Failed(e.clone()),
                });
            }
            let cancel_flag = control.map(DecodeControl::cancel_flag);
            let entry = match hevc_dec::parse_base_parameter_sets_with_cancel(
                &config.nal_units,
                cancel_flag.as_ref(),
            ) {
                Ok(sets) => {
                    let meta = HevcMeta::from_sets(&sets);
                    CachedEntry::Parsed(CachedHevcConfig {
                        meta,
                        sets: slot.allow_sets.then(|| Box::new(sets)),
                    })
                }
                Err(HevcError::Cancelled) => return Err(Error::Cancelled),
                Err(err) => CachedEntry::Failed(err),
            };
            let _ = slot.entry.set(entry);
            let entry = slot.entry.get().expect("slot initialized");
            Ok(match entry {
                CachedEntry::Parsed(c) => CacheLookup::Hit(config, c),
                CachedEntry::Failed(e) => CacheLookup::Failed(e.clone()),
            })
        }

        pub(crate) fn coded_pixels(
            &self,
            file: &HeifFile<'_>,
            id: ItemId,
            control: Option<&DecodeControl>,
        ) -> Result<Option<u64>, Error> {
            match self.get_with_config(file, id, control)? {
                CacheLookup::Hit(_, cached) => Ok(cached.meta.sps_pixels),
                CacheLookup::Failed(_) => Ok(None),
                CacheLookup::Uncached => Ok(file
                    .hevc_config(id)?
                    .and_then(|config| sps_pixels(&config.nal_units))),
            }
        }

        pub(crate) fn item_depth_and_matrix(
            &self,
            file: &HeifFile<'_>,
            id: ItemId,
        ) -> Result<Option<(u8, Option<u16>)>, Error> {
            match self.get_with_config(file, id, None)? {
                CacheLookup::Hit(config, cached) => Ok(Some(match cached.meta.sps_info {
                    Some((_, _, bit_depth, m)) => (bit_depth, Some(m)),
                    None => (config.bit_depth_luma.max(config.bit_depth_chroma), Some(2)),
                })),
                CacheLookup::Failed(err) => Err(err.into()),
                CacheLookup::Uncached => match file.hevc_config(id)? {
                    Some(config) => {
                        let (bit_depth, m) = crate::heif::hevc_coding(config)?;
                        Ok(Some((bit_depth, Some(m))))
                    }
                    None => Ok(None),
                },
            }
        }

        pub(crate) fn sps_info<'a>(
            &self,
            file: &'a HeifFile<'_>,
            id: ItemId,
        ) -> Result<(&'a HevcConfig, Option<super::SpsInfo>), Error> {
            match self.get_with_config(file, id, None)? {
                CacheLookup::Hit(config, cached) => Ok((config, cached.meta.sps_info)),
                CacheLookup::Failed(err) => Err(err.into()),
                CacheLookup::Uncached => {
                    let config = file
                        .hevc_config(id)?
                        .ok_or(heifer_isobmff::Error::MissingBox(FourCC(*b"hvcC")))?;
                    Ok((config, sps_from_config(config)?))
                }
            }
        }
    }

    fn hevc_config_indexed<'a>(
        file: &'a HeifFile<'_>,
        id: ItemId,
    ) -> Result<Option<(usize, &'a HevcConfig)>, Error> {
        let _ = file.item_properties(id)?;
        let item = file.item(id)?;
        for association in &item.properties {
            if let Some(idx) = usize::from(association.index).checked_sub(1)
                && let Some(Property::HevcConfig(config)) = file.properties.get(idx)
            {
                return Ok(Some((idx, config)));
            }
        }
        Ok(None)
    }

    fn sps_info_from_sets(sets: &ParameterSets) -> Option<(u32, u32, u8, u16)> {
        let sps = sets
            .pps
            .iter()
            .flatten()
            .find_map(|pps| sets.sps[usize::from(pps.pps_seq_parameter_set_id)].as_ref())
            .or_else(|| sets.sps.iter().flatten().next())?;
        let (w, h) = sps.output_size();
        let matrix = sps.vui.as_ref().map_or(2, |v| v.matrix_coeffs);
        Some((
            w,
            h,
            sps.bit_depth_luma.max(sps.bit_depth_chroma),
            u16::from(matrix),
        ))
    }

    /// Returns `(width, height, bit_depth, matrix)` from the parameter sets in `config`, if any.
    pub(crate) fn sps_from_config(
        config: &HevcConfig,
    ) -> Result<Option<(u32, u32, u8, u16)>, Error> {
        let sets = parameter_sets(&config.nal_units)?;
        Ok(sps_info_from_sets(&sets))
    }

    /// Pixels of the largest picture that HEVC parameter sets allow, before cropping.
    pub(crate) fn sps_pixels(nal_units: &[Vec<u8>]) -> Option<u64> {
        let sets = parameter_sets(nal_units).ok()?;
        let size = |sps: &Sps| {
            u64::from(sps.pic_width_in_luma_samples) * u64::from(sps.pic_height_in_luma_samples)
        };
        sets.sps.iter().flatten().map(size).max()
    }

    fn parameter_sets(nal_units: &[Vec<u8>]) -> Result<ParameterSets, Error> {
        Ok(hevc_dec::parse_base_parameter_sets(nal_units)?)
    }

    /// The colour primaries and transfer characteristics declared by the HEVC VUI of a coded item,
    /// when both are specified (not 2, "unspecified").
    pub(crate) fn vui_colour_cached(
        file: &HeifFile<'_>,
        id: ItemId,
        cache: Option<&ConfigCache>,
    ) -> Result<Option<(u16, u16)>, Error> {
        let item_type = file.item(id)?.item_type;
        if item_type != FourCC(*b"hvc1") && item_type != FourCC(*b"hev1") {
            return Ok(None);
        }
        let cached_hit = if let Some(cache) = cache {
            match cache.get_with_config(file, id, None)? {
                CacheLookup::Hit(_, cached) => {
                    if let Some(colour) = cached.meta.vui_colour {
                        return Ok(Some(colour));
                    }
                    if item_type == FourCC(*b"hvc1") {
                        return Ok(None);
                    }
                    true
                }
                CacheLookup::Failed(err) => return Err(err.into()),
                CacheLookup::Uncached => false,
            }
        } else {
            false
        };
        if !cached_hit {
            let Some(config) = file.hevc_config(id)? else {
                return Ok(None);
            };
            let sets = hevc_dec::parse_base_parameter_sets(&config.nal_units)?;
            if let Some(colour) = sps_colour(&sets) {
                return Ok(Some(colour));
            }
            if item_type == FourCC(*b"hvc1") {
                return Ok(None);
            }
        }
        let mut sets = ParameterSets::default();
        sets.add_raw_units(split_annex_b(&file.hevc_bitstream(id)?), true, None)?;
        Ok(sps_colour(&sets))
    }

    /// The colour primaries and transfer characteristics declared by the VUI of a parsed SPS, when
    /// both are specified.
    fn sps_colour(sets: &ParameterSets) -> Option<(u16, u16)> {
        sets.sps.iter().flatten().find_map(|sps| {
            let vui = sps.vui.as_ref()?;
            (vui.colour_primaries != 2 && vui.transfer_characteristics != 2).then_some((
                u16::from(vui.colour_primaries),
                u16::from(vui.transfer_characteristics),
            ))
        })
    }

    /// Decodes a predictively coded image item (`pred` references, ISO/IEC 23008-12 §6.4.12).
    pub(crate) fn decode_predicted(
        file: &HeifFile<'_>,
        refs: &[ItemId],
        id: ItemId,
        options: DecodeOptions,
        control: Option<&DecodeControl>,
        cache: Option<&ConfigCache>,
    ) -> Result<Frame, Error> {
        let mut decoder = heifer_hevc_dec::SequenceDecoder::new(options);
        if let Some(control) = control {
            decoder.set_cancel(control.cancel_flag());
        }
        let mut decode_one = |item: ItemId| -> Result<Frame, Error> {
            if let Some(cache) = cache {
                match cache.get_with_config(file, item, control)? {
                    CacheLookup::Hit(config, cached) if cached.sets.is_some() => {
                        let data = file.item_data(item)?;
                        let units = hevc_sample_nal_units(config.nal_length_size, &data)?;
                        return Ok(frame_of(
                            decoder.decode_units(cached.sets.as_deref(), units)?,
                        ));
                    }
                    CacheLookup::Failed(err) => return Err(err.into()),
                    _ => {}
                }
            }
            let missing = heifer_isobmff::Error::MissingBox(FourCC(*b"hvcC"));
            let config = file.hevc_config(item)?.ok_or(missing)?;
            let data = file.item_data(item)?;
            Ok(frame_of(
                decoder.decode_units(None, hevc_nal_units(config, &data)?)?,
            ))
        };
        for &item in refs {
            decode_one(item)?;
        }
        decode_one(id)
    }

    /// Decodes the picture of an `hvc1` item, whose data are only copied if the file scatters them.
    pub(crate) fn decode_item_cached<'w>(
        file: &HeifFile<'_>,
        id: ItemId,
        options: DecodeOptions,
        workspace: &'w mut DecodeWorkspace,
        cache: Option<&ConfigCache>,
        control: Option<&DecodeControl>,
    ) -> Result<PictureView<'w>, Error> {
        if let Some(cache) = cache {
            match cache.get_with_config(file, id, control)? {
                CacheLookup::Hit(config, cached) if cached.sets.is_some() => {
                    let sets = cached.sets.as_deref().expect("checked");
                    let data = file.item_data(id)?;
                    let units = hevc_sample_nal_units(config.nal_length_size, &data)?;
                    return Ok(view_of(
                        hevc_dec::decode_units_with_sets_view_into(
                            sets, units, options, workspace,
                        )?
                        .0,
                    ));
                }
                CacheLookup::Failed(err) => return Err(err.into()),
                _ => {}
            }
        }
        let missing = heifer_isobmff::Error::MissingBox(FourCC(*b"hvcC"));
        let config = file.hevc_config(id)?.ok_or(missing)?;
        let data = file.item_data(id)?;
        let units = hevc_nal_units(config, &data)?;
        Ok(view_of(
            hevc_dec::decode_units_view_into(units, options, workspace)?.0,
        ))
    }

    /// Like [`decode_item_cached`], giving the picture to `rows` from the top down.
    pub(crate) fn decode_item_by_rows(
        file: &HeifFile<'_>,
        id: ItemId,
        options: DecodeOptions,
        workspace: &mut DecodeWorkspace,
        cache: Option<&ConfigCache>,
        control: Option<&DecodeControl>,
        rows: &mut TakeRows<'_>,
    ) -> Result<(), Error> {
        let mut forward = |view: &DecodedFrameView<'_>, count: u32| rows(&view_of(*view), count);
        if let Some(cache) = cache {
            match cache.get_with_config(file, id, control)? {
                CacheLookup::Hit(config, cached) if cached.sets.is_some() => {
                    let data = file.item_data(id)?;
                    let units = hevc_sample_nal_units(config.nal_length_size, &data)?;
                    let sets = cached.sets.as_deref();
                    return Ok(hevc_dec::decode_units_by_rows(
                        sets,
                        units,
                        options,
                        workspace,
                        &mut forward,
                    )?);
                }
                CacheLookup::Failed(err) => return Err(err.into()),
                _ => {}
            }
        }
        let missing = heifer_isobmff::Error::MissingBox(FourCC(*b"hvcC"));
        let config = file.hevc_config(id)?.ok_or(missing)?;
        let data = file.item_data(id)?;
        let units = hevc_nal_units(config, &data)?;
        Ok(hevc_dec::decode_units_by_rows(
            None,
            units,
            options,
            workspace,
            &mut forward,
        )?)
    }

    /// The error of decoding sample `index`.
    pub(crate) fn decode_error(e: HevcError, index: usize) -> Error {
        match e {
            HevcError::Unimplemented(msg @ "picture larger than the configured size limit") => {
                Error::LimitExceeded(msg)
            }
            HevcError::Unimplemented(what) => {
                Error::Unsupported(format!("sequence frame {index}: {what}"))
            }
            e => e.into(),
        }
    }

    /// What the layers of `track` hold, from its parameter sets.
    pub(crate) fn layers_of(track: &Track) -> Layers {
        let mut decoder = heifer_hevc_dec::SequenceDecoder::new(DecodeOptions::new());
        let read = track.hevc_config.as_ref().is_some_and(|config| {
            heifer_isobmff::hevc_annex_b(config, &[])
                .is_ok_and(|sets| decoder.add_parameter_sets(&sets).is_ok())
        });
        if !read {
            return Layers::default();
        }
        let ids = decoder.view_ids();
        let views = decoder.view_layers();
        let eye = |(i, layer): (usize, &u8)| {
            let left = match (decoder.stereo_view_ids(), track.eyes_reversed) {
                (Some((left, right)), _) => {
                    let &(_, view) = ids.iter().find(|(id, _)| id == layer)?;
                    (view == left || view == right).then_some(view == left)?
                }
                (None, Some(reversed)) if views.len() == 2 => (i == 0) != reversed,
                _ => return None,
            };
            Some(if left { Eye::Left } else { Eye::Right })
        };
        Layers {
            alpha: decoder.alpha_layer().is_some(),
            views: views.iter().enumerate().map(eye).collect(),
        }
    }

    /// Decodes the pictures of a sample, `None` for one to skip.
    pub(crate) fn decode_sample(
        decoder: &mut SequenceDecoder,
        stream: &[u8],
        views: bool,
    ) -> Result<Option<Pictures>, HevcError> {
        let alpha = decoder.0.alpha_layer();
        let views = if views {
            decoder.0.view_layers()
        } else {
            Vec::new()
        };
        if alpha.is_none() && views.len() < 2 {
            let frame = decoder.0.decode_native_or_skip(stream)?;
            return Ok(frame.map(|frame| Pictures::new(NativeFrame::Hevc(SequencePicture(frame)))));
        }
        let wanted: Vec<u8> = [0].into_iter().chain(alpha).chain(views.clone()).collect();
        let mut layers = decoder.0.decode_chosen_layers(stream, &wanted)?;
        if layers.is_empty() {
            return Ok(None);
        }
        let mut take = |layer: u8| {
            let at = layers
                .iter()
                .position(|f: &LayerFrame| f.layer_id == layer)?;
            Some(layers.swap_remove(at).frame)
        };
        let missing = HevcError::Invalid("a layer is missing from the picture");
        let mut pictures =
            Pictures::new(NativeFrame::U16(frame_of(take(0).ok_or(missing.clone())?)));
        if let Some(mut plane) = alpha.and_then(&mut take) {
            if let Some(info) = decoder.0.alpha_channel_info() {
                pictures.premultiplied = info.premultiplied;
                stretch_alpha(&mut plane, info);
            }
            pictures.alpha = Some(NativeFrame::U16(frame_of(plane)));
        }
        for &layer in views.iter().skip(1) {
            let view = take(layer).ok_or(missing.clone())?;
            pictures.views.push(NativeFrame::U16(frame_of(view)));
        }
        Ok(Some(pictures))
    }

    /// Gives the samples of an alpha plane the values from 0, transparent, to the largest one, opaque.
    fn stretch_alpha(plane: &mut hevc_dec::Frame, info: AlphaChannelInfo) {
        let max = (1i64 << plane.bit_depth[0]) - 1;
        let (transparent, opaque) = (i64::from(info.transparent), i64::from(info.opaque));
        if info.bit_depth != plane.bit_depth[0] || transparent == opaque {
            return;
        }
        plane.full_range = true;
        if (transparent, opaque) == (0, max) && !info.increment {
            return;
        }
        let range = opaque - transparent;
        for v in &mut plane.planes[0] {
            let sample = i64::from(*v);
            let sample = sample + i64::from(info.increment && sample > transparent.min(opaque));
            let scaled = ((sample - transparent) * max * 2 + range) / (range * 2);
            *v = scaled.clamp(0, max) as u16;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn alpha_samples_are_stretched_to_the_whole_range() {
            let stretched = |payload: [u8; 4]| {
                let mut decoder = heifer_hevc_dec::SequenceDecoder::new(DecodeOptions::new());
                let message = [&[0, 0, 1, 0x4e, 1, 165, 4], &payload[..], &[0x80]].concat();
                decoder.add_parameter_sets(&message).unwrap();
                let samples = vec![0, 16, 126, 235, 255];
                let mut plane = hevc_dec::Frame {
                    widths: [5, 0, 0],
                    heights: [1, 0, 0],
                    planes: [samples, vec![], vec![]],
                    bit_depth: [8; 2],
                    chroma_format: 0,
                    full_range: false,
                    matrix_coeffs: 2,
                };
                stretch_alpha(&mut plane, decoder.alpha_channel_info().unwrap());
                assert!(plane.full_range);
                plane.planes[0].clone()
            };
            // From 0 to 255, from 16 to 235, from 255 to 0, and from 0 to 256 without the value 1.
            assert_eq!(stretched([0, 0, 0x7f, 0x80]), [0, 16, 126, 235, 255]);
            assert_eq!(stretched([0, 0x10, 0x75, 0x80]), [0, 0, 128, 255, 255]);
            assert_eq!(stretched([0, 0xff, 0, 0]), [255, 239, 129, 20, 0]);
            assert_eq!(stretched([0, 0, 0x80, 0x40]), [0, 17, 127, 235, 255]);
        }

        #[test]
        fn hevc_config_cache_is_zero_for_unshared_configs_and_caps_stored_sets() {
            use heifer_isobmff::writer::{HeifWriter, ImageSpec};

            let mut writer = HeifWriter::new();
            let mut first = None;
            for i in 0..200u16 {
                let mut config = HevcConfig::new(1, 90, 1, 8, vec![vec![0x40, 0x01, i as u8]]);
                config.level_idc = (i % 250) as u8;
                let id = writer.add_image(&ImageSpec::new(16, 16, config, &[]));
                first.get_or_insert(id);
            }
            writer.set_primary(first.unwrap());
            let data = writer.finish();
            let file = HeifFile::parse(&data).unwrap();
            let cache = ConfigCache::with_mode(&file, false);
            assert_eq!(cache.slots.len(), 0);
            let meta_cache = ConfigCache::with_mode(&file, true);
            assert_eq!(meta_cache.slots.len(), 0);
        }
    }
}

#[cfg(not(feature = "heic"))]
mod inner {
    use heifer_isobmff::boxes::HevcConfig;
    use heifer_isobmff::track::Track;
    use heifer_isobmff::{HeifFile, ItemId};

    use crate::heif::sequence::Layers;
    use crate::picture::{Frame, PictureView};
    use crate::{DecodeControl, Error};

    pub(crate) struct HevcError;

    impl From<HevcError> for Error {
        fn from(_: HevcError) -> Self {
            no_heic()
        }
    }

    pub(crate) fn no_heic() -> Error {
        Error::Unsupported("HEIC decoding requires the `heic` feature".into())
    }

    #[derive(Clone, Copy, Default)]
    pub(crate) struct DecodeOptions {
        pub(crate) max_pixels: u64,
    }

    impl DecodeOptions {
        pub(crate) fn new() -> Self {
            Self::default()
        }
        pub(crate) fn with_max_pixels(self, max_pixels: u64) -> Self {
            Self { max_pixels }
        }
        pub(crate) fn with_max_threads(self, _max_threads: usize) -> Self {
            self
        }
    }

    #[derive(Default)]
    pub(crate) struct DecodeWorkspace {}

    impl DecodeWorkspace {
        pub(crate) fn set_cancel(&mut self, _flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {}
    }

    pub(crate) type TakeRows<'t> = dyn FnMut(&PictureView<'_>, u32) -> bool + Send + Sync + 't;

    pub(crate) struct SequenceDecoder;

    impl SequenceDecoder {
        pub(crate) fn new(_options: DecodeOptions) -> Self {
            Self
        }
        pub(crate) fn set_cancel(&mut self, _flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {}
        pub(crate) fn add_parameter_sets(&mut self, _stream: &[u8]) -> Result<(), HevcError> {
            Err(HevcError)
        }
        pub(crate) fn decode_ahead(&mut self, _stream: &[u8]) -> bool {
            false
        }
        pub(crate) fn pictures_ahead(&self) -> usize {
            0
        }
    }

    pub(crate) struct ConfigCache;

    impl ConfigCache {
        pub(crate) fn with_mode(_file: &HeifFile<'_>, _meta_only: bool) -> Self {
            Self
        }
        pub(crate) fn coded_pixels(
            &self,
            _file: &HeifFile<'_>,
            _id: ItemId,
            _control: Option<&DecodeControl>,
        ) -> Result<Option<u64>, Error> {
            Ok(None)
        }
        pub(crate) fn item_depth_and_matrix(
            &self,
            file: &HeifFile<'_>,
            id: ItemId,
        ) -> Result<Option<(u8, Option<u16>)>, Error> {
            match file.hevc_config(id)? {
                Some(config) => {
                    let (bit_depth, m) = crate::heif::hevc_coding(config)?;
                    Ok(Some((bit_depth, Some(m))))
                }
                None => Ok(None),
            }
        }
        pub(crate) fn sps_info<'a>(
            &self,
            file: &'a HeifFile<'_>,
            id: ItemId,
        ) -> Result<(&'a HevcConfig, Option<super::SpsInfo>), Error> {
            let config = file
                .hevc_config(id)?
                .ok_or(heifer_isobmff::Error::MissingBox(heifer_isobmff::FourCC(
                    *b"hvcC",
                )))?;
            Ok((config, None))
        }
    }

    pub(crate) fn unescape_rbsp(_data: &[u8]) -> Vec<u8> {
        Vec::new()
    }

    pub(crate) fn sps_from_config(
        _config: &HevcConfig,
    ) -> Result<Option<(u32, u32, u8, u16)>, Error> {
        Ok(None)
    }

    pub(crate) fn sps_pixels(_nal_units: &[Vec<u8>]) -> Option<u64> {
        None
    }

    pub(crate) fn vui_colour_cached(
        _file: &HeifFile<'_>,
        _id: ItemId,
        _cache: Option<&ConfigCache>,
    ) -> Result<Option<(u16, u16)>, Error> {
        Ok(None)
    }

    pub(crate) fn decode_predicted(
        _file: &HeifFile<'_>,
        _refs: &[ItemId],
        _id: ItemId,
        _options: DecodeOptions,
        _control: Option<&DecodeControl>,
        _cache: Option<&ConfigCache>,
    ) -> Result<Frame, Error> {
        Err(no_heic())
    }

    pub(crate) fn decode_item_cached<'w>(
        _file: &HeifFile<'_>,
        _id: ItemId,
        _options: DecodeOptions,
        _workspace: &'w mut DecodeWorkspace,
        _cache: Option<&ConfigCache>,
        _control: Option<&DecodeControl>,
    ) -> Result<PictureView<'w>, Error> {
        Err(no_heic())
    }

    pub(crate) fn decode_item_by_rows(
        _file: &HeifFile<'_>,
        _id: ItemId,
        _options: DecodeOptions,
        _workspace: &mut DecodeWorkspace,
        _cache: Option<&ConfigCache>,
        _control: Option<&DecodeControl>,
        _rows: &mut TakeRows<'_>,
    ) -> Result<(), Error> {
        Err(no_heic())
    }

    pub(crate) fn decode_error(_e: HevcError, _index: usize) -> Error {
        no_heic()
    }

    pub(crate) fn layers_of(_track: &Track) -> Layers {
        Layers::default()
    }

    pub(crate) fn decode_sample(
        _decoder: &mut SequenceDecoder,
        _stream: &[u8],
        _views: bool,
    ) -> Result<Option<crate::heif::sequence::Pictures>, HevcError> {
        Err(HevcError)
    }
}

pub(crate) use inner::*;

/// Ensures `vui_colour_cached` is used across both configurations.
#[allow(dead_code)]
pub(crate) fn vui_colour(file: &HeifFile<'_>, id: ItemId) -> Result<Option<(u16, u16)>, Error> {
    vui_colour_cached(file, id, None)
}
