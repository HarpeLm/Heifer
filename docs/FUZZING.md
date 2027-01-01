# Fuzzing

Sixteen fuzz targets run continuously on CI: **13,246+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,419 | 25 | 1,444 |
| `hevc` | 1,225 | 0 | 1,225 |
| `decode` | 1,083 | 0 | 1,083 |
| `container` | 1,081 | 0 | 1,081 |
| `cabac` | 1,075 | 0 | 1,075 |
| `parallel` | 1,073 | 0 | 1,073 |
| `encode` | 1,018 | 0 | 1,018 |
| `preview` | 954 | 21 | 975 |
| `gain_map` | 932 | 21 | 954 |
| `info` | 861 | 20 | 881 |
| `image_decoder` | 861 | 16 | 876 |
| `av1_encode` | 869 | 0 | 869 |
| `webp` | 315 | 0 | 315 |
| `webp_encode` | 178 | 0 | 178 |
| `tiff` | 164 | 0 | 164 |
| `png` | 112 | 0 | 112 |
| `jpeg` | 14 | 0 | 14 |
| `jpeg_encode` | 14 | 0 | 14 |
| **Total** | **13,247** | **104** | **13,351** |
<!-- fuzz-hours:end -->
