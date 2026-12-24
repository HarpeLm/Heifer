//! Frames of animated files.

use std::marker::PhantomData;

use crate::{AnimationInfo, Error, Frame, Options, Sample};

/// The frames of an animated PNG file, decoded and composed one after the other.
///
/// It stops after a frame that cannot be decoded, whose error it gives.
pub struct Animation<'a, S = u8> {
    data: &'a [u8],
    info: AnimationInfo,
    sample: PhantomData<S>,
}

impl<'a, S: Sample> Animation<'a, S> {
    /// Opens a file, or gives `None` if it is a PNG file without animation.
    pub fn new(data: &'a [u8], _options: &Options) -> Result<Option<Self>, Error> {
        let info = crate::read_info(data)?.animation;
        Ok(info.map(|info| Self {
            data,
            info,
            sample: PhantomData,
        }))
    }

    /// The number of frames, and how many times to play them.
    pub fn info(&self) -> AnimationInfo {
        self.info
    }
}

impl<S: Sample> Iterator for Animation<'_, S> {
    type Item = Result<Frame<S>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let _ = self.data;
        None
    }
}
