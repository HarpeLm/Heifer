//! JPEG thumbnails of HEIF files, the only ones that Fujifilm cameras write.

#[cfg(feature = "jpeg")]
mod inner {
    use heifer_isobmff::boxes::Property;
    use heifer_isobmff::{HeifFile, ItemId};

    use crate::heif::{fold_transforms, transforms};
    use crate::{Error, Image, Options, Sample};

    impl From<heifer_jpeg::Error> for Error {
        fn from(e: heifer_jpeg::Error) -> Self {
            use heifer_jpeg::Error as E;
            match e {
                E::Limits => Self::LimitExceeded("image exceeds size limit"),
                E::Unsupported(_) | E::UnsupportedPrecision(_) => {
                    Self::Unsupported(format!("JPEG: {e}"))
                }
                e => Self::Jpeg(e),
            }
        }
    }

    /// Decodes the JPEG thumbnail `id` of the primary image, and turns it as that image is displayed.
    pub(crate) fn decode_thumbnail<S: Sample>(
        file: &HeifFile<'_>,
        id: ItemId,
        options: &Options,
    ) -> Result<Image<S>, Error> {
        let mut limits = heifer_jpeg::Options::new();
        limits.max_pixels = options.max_pixels_for::<S>();
        if options.max_memory_bytes != 0 {
            limits.max_alloc = options.max_memory_bytes;
        }
        limits.max_threads = options.max_threads;
        let image: Image<S> = heifer_jpeg::decode_with_options(&file.item_data(id)?, &limits)?;

        let size = (image.width, image.height);
        let mut own = transforms(file, id)?.peekable();
        let (crop, turn) = if own.peek().is_some() {
            fold_transforms(size, own)?
        } else if turns_with_photo(file, size)? {
            // Cameras only say on the photo that it is turned.
            let turns = transforms(file, file.primary_id)?
                .filter(|p| matches!(p, Property::Rotation(_) | Property::Mirror(_)));
            fold_transforms(size, turns)?
        } else {
            Default::default()
        };
        let image = match crop {
            Some((x, y, w, h)) => image.into_cropped(x, y, w, h),
            None => image,
        };
        Ok(turn.apply(image))
    }

    /// Whether a thumbnail lies as the photo is stored: else it was turned already.
    fn turns_with_photo(file: &HeifFile<'_>, (width, height): (u32, u32)) -> Result<bool, Error> {
        let photo = file.image_size(file.primary_id)?;
        Ok(photo.is_none_or(|(w, h)| (w > h) == (width > height)))
    }
}

#[cfg(not(feature = "jpeg"))]
mod inner {
    use heifer_isobmff::{HeifFile, ItemId};

    use crate::{Error, Image, Options, Sample};

    pub(crate) fn decode_thumbnail<S: Sample>(
        _file: &HeifFile<'_>,
        _id: ItemId,
        _options: &Options,
    ) -> Result<Image<S>, Error> {
        Err(Error::Unsupported(
            "JPEG thumbnails require the `jpeg` feature".into(),
        ))
    }
}

pub(crate) use inner::*;
