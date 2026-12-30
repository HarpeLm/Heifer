# heifer-deflate

Deflate (RFC 1951) and zlib (RFC 1950) compression and decompression for the Heifer codecs, in safe
Rust and without dependencies: `heifer-png` and `heifer-tiff` use it.

Part of [Heifer](https://github.com/memsafe-codecs/Heifer). Its functions are those that these codecs need:
data are in memory, not in streams.

Licensed under MIT or Apache-2.0, at your option.
