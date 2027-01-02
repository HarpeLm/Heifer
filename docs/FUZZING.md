# Fuzzing

Sixteen fuzz targets run continuously on CI: **13,594+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,436 | 25 | 1,461 |
| `hevc` | 1,265 | 0 | 1,265 |
| `decode` | 1,105 | 0 | 1,105 |
| `container` | 1,093 | 0 | 1,093 |
| `parallel` | 1,091 | 0 | 1,091 |
| `cabac` | 1,088 | 0 | 1,088 |
| `encode` | 1,036 | 0 | 1,036 |
| `preview` | 975 | 21 | 997 |
| `gain_map` | 950 | 21 | 971 |
| `info` | 874 | 20 | 894 |
| `image_decoder` | 873 | 16 | 889 |
| `av1_encode` | 886 | 0 | 886 |
| `webp` | 340 | 0 | 340 |
| `webp_encode` | 195 | 0 | 195 |
| `tiff` | 181 | 0 | 181 |
| `png` | 124 | 0 | 124 |
| `jpeg_encode` | 42 | 0 | 42 |
| `jpeg` | 41 | 0 | 41 |
| **Total** | **13,595** | **104** | **13,699** |
<!-- fuzz-hours:end -->
