# Fuzzing

Sixteen fuzz targets run continuously on CI: **13,123+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,412 | 25 | 1,438 |
| `hevc` | 1,212 | 0 | 1,212 |
| `decode` | 1,077 | 0 | 1,077 |
| `container` | 1,075 | 0 | 1,075 |
| `cabac` | 1,069 | 0 | 1,069 |
| `parallel` | 1,067 | 0 | 1,067 |
| `encode` | 1,012 | 0 | 1,012 |
| `preview` | 947 | 21 | 969 |
| `gain_map` | 926 | 21 | 948 |
| `info` | 855 | 20 | 875 |
| `image_decoder` | 855 | 16 | 870 |
| `av1_encode` | 863 | 0 | 863 |
| `webp` | 302 | 0 | 302 |
| `webp_encode` | 172 | 0 | 172 |
| `tiff` | 158 | 0 | 158 |
| `png` | 106 | 0 | 106 |
| `jpeg` | 8 | 0 | 8 |
| `jpeg_encode` | 8 | 0 | 8 |
| **Total** | **13,124** | **104** | **13,228** |
<!-- fuzz-hours:end -->
