//! Decoding of images.

use crate::{Error, Image, ImageInfo, Metadata, Options, Sample, Samples};

pub(crate) fn read_info(_data: &[u8]) -> Result<ImageInfo, Error> {
    Err(Error::NotPng)
}

pub(crate) fn read_metadata(_data: &[u8]) -> Result<Metadata, Error> {
    Err(Error::NotPng)
}

pub(crate) fn decode<S: Sample>(_data: &[u8], _options: &Options) -> Result<Image<S>, Error> {
    Err(Error::NotPng)
}

pub(crate) fn decode_samples(_data: &[u8], _options: &Options) -> Result<Samples, Error> {
    Err(Error::NotPng)
}
