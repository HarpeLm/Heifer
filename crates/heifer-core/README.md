# heifer-core

Types shared by the Heifer codecs: `Image` (RGBA samples with their geometric transforms),
`Sample`, and `DecodeControl` / `DecodeProgress` for cancellation and progress reporting. No
dependencies, no `unsafe`.

Part of [Heifer](https://github.com/memsafe-codecs/Heifer). To decode or encode images, use the
[`heifer`](https://crates.io/crates/heifer) crate, which re-exports these types.

Licensed under MIT or Apache-2.0, at your option.
