# Fuzzing

Sixteen fuzz targets run continuously on CI: **13,148+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,414 | 25 | 1,439 |
| `hevc` | 1,215 | 0 | 1,215 |
| `decode` | 1,078 | 0 | 1,078 |
| `container` | 1,076 | 0 | 1,076 |
| `cabac` | 1,070 | 0 | 1,070 |
| `parallel` | 1,068 | 0 | 1,068 |
| `encode` | 1,013 | 0 | 1,013 |
| `preview` | 949 | 21 | 970 |
| `gain_map` | 927 | 21 | 949 |
| `info` | 856 | 20 | 876 |
| `image_decoder` | 856 | 16 | 872 |
| `av1_encode` | 864 | 0 | 864 |
| `webp` | 305 | 0 | 305 |
| `webp_encode` | 173 | 0 | 173 |
| `tiff` | 159 | 0 | 159 |
| `png` | 107 | 0 | 107 |
| `jpeg` | 9 | 0 | 9 |
| `jpeg_encode` | 9 | 0 | 9 |
| **Total** | **13,149** | **104** | **13,253** |
<!-- fuzz-hours:end -->
