//! Reading of metadata: not written yet.

use crate::{Error, Metadata};

pub(crate) fn read_metadata(_data: &[u8]) -> Result<Metadata, Error> {
    Err(Error::Unsupported("metadata"))
}
