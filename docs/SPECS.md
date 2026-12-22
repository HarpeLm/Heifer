# Specifications & references

- ISO/IEC 14496-12 — ISO Base Media File Format (freely available from ISO's public standards list)
- ISO/IEC 23008-12 — HEIF
- ISO/IEC 23001-17 — uncompressed image items (`unci`, `uncC`, `cmpd`), decoded as primary and auxiliary images
- ITU-T H.265 — HEVC (free PDF on itu.int) — focus on: NAL units, VPS/SPS/PPS, slice header, coding tree, intra prediction (8.4), transforms (8.6), CABAC (9.3)
- RFC 6386 — VP8 (lossy WebP)
- RFC 9649 — WebP container, VP8L (lossless), alpha and animation
- libheif (reference implementation, C++) — https://github.com/strukturag/libheif
- heif-oxide — https://github.com/dan335/heif-oxide
- rust_h265 — https://github.com/roticv/rust_h265
