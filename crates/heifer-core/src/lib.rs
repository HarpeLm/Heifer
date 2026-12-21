//! Types shared by the Heifer codecs: decoded RGBA [`Image`]s and their [`Sample`]s, and
//! [`DecodeControl`] / [`DecodeProgress`] for cancelling long decodes and reporting progress.
//!
//! The [`heifer`](https://docs.rs/heifer) crate re-exports all of them.

mod control;
mod image;

pub use control::{DecodeControl, DecodeProgress};
pub use image::{Image, Sample};
