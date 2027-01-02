# Fuzzing

Sixteen fuzz targets run continuously on CI: **13,554+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,434 | 25 | 1,459 |
| `hevc` | 1,261 | 0 | 1,261 |
| `decode` | 1,103 | 0 | 1,103 |
| `container` | 1,091 | 0 | 1,091 |
| `parallel` | 1,089 | 0 | 1,089 |
| `cabac` | 1,086 | 0 | 1,086 |
| `encode` | 1,034 | 0 | 1,034 |
| `preview` | 973 | 21 | 995 |
| `gain_map` | 948 | 21 | 970 |
| `info` | 872 | 20 | 892 |
| `image_decoder` | 871 | 16 | 887 |
| `av1_encode` | 884 | 0 | 884 |
| `webp` | 336 | 0 | 336 |
| `webp_encode` | 193 | 0 | 193 |
| `tiff` | 180 | 0 | 180 |
| `png` | 122 | 0 | 122 |
| `jpeg_encode` | 39 | 0 | 39 |
| `jpeg` | 39 | 0 | 39 |
| **Total** | **13,555** | **104** | **13,659** |
<!-- fuzz-hours:end -->
